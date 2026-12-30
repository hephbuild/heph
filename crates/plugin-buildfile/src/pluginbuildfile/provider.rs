use crate::pluginbuildfile::checks::loads::{ParsedLoads, walk_package};
use crate::pluginbuildfile::checks::targets::{self, CheckKind, ChecksOptions, ShadowedChecks};
use crate::pluginbuildfile::run_file::{PkgEval, RunResult};
use crate::pluginbuildfile::types::DriverKwargs;
use anyhow::Context;
use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hcore::hmemoizer::Memoizer;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::{DriverSchemaSlot, DriverSchemas};
use hplugin::function::{FunctionRegistry, FunctionSlot};
use hplugin::provider::GetError::NotFound;
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ListedFacts, ProbeRequest, ProbeResponse,
    Provider as EProvider, State, TargetMeta, TargetSpec,
};
use hwalk::{CachedWalker, Ignore};
use once_cell::sync::OnceCell;
use starlark::environment::Globals;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The BUILD-file name patterns used when a workspace's buildfile-provider
/// config does not list its own `patterns`. Literal `BUILD` plus the `*.BUILD`
/// glob (e.g. `foo.BUILD`).
pub fn default_build_file_patterns() -> Vec<glob::Pattern> {
    ["BUILD", "*.BUILD"]
        .into_iter()
        .map(|p| glob::Pattern::new(p).expect("valid default build pattern"))
        .collect()
}

/// Compile the `patterns` option from a buildfile-provider config into globs,
/// falling back to [`default_build_file_patterns`] when absent, empty, or
/// uncompilable. Shared by the engine provider, the LSP, and the formatter so
/// all agree on which files are BUILD files.
pub fn build_file_patterns_from_options(
    opts: &hplugin::config::Options,
) -> anyhow::Result<Vec<glob::Pattern>> {
    let names: Option<Vec<String>> =
        hplugin::config::decode_opt(opts, "buildfile provider", "patterns")?;
    let Some(names) = names.filter(|n| !n.is_empty()) else {
        return Ok(default_build_file_patterns());
    };
    names
        .into_iter()
        .map(|p| glob::Pattern::new(&p).with_context(|| format!("invalid buildfile pattern `{p}`")))
        .collect()
}

/// The buildfile-provider settings the formatter needs, resolved from a
/// workspace `.hephconfig2`. Hands callers (the `build-fmt` command, the LSP)
/// the patterns + indent with all config loading, decoding, and defaults
/// handled here — they only supply a root.
pub struct FormatSettings {
    pub patterns: Vec<glob::Pattern>,
    pub indent: usize,
}

impl FormatSettings {
    /// Resolve from an optional workspace root. `None` — or a root with no
    /// buildfile config — yields the defaults.
    pub fn resolve(root: Option<&Path>) -> Self {
        let opts = root.map(buildfile_options).unwrap_or_default();
        FormatSettings {
            patterns: build_file_patterns_from_options(&opts)
                .unwrap_or_else(|_| default_build_file_patterns()),
            indent: build_file_indent_from_options(&opts).unwrap_or(DEFAULT_INDENT),
        }
    }
}

/// The buildfile builtin-provider's `options:` map from the workspace config at
/// `root`, or empty defaults when there is no config / no buildfile entry.
/// Mirrors how the engine resolves a built-in provider's options.
fn buildfile_options(root: &Path) -> hplugin::config::Options {
    hconfig::load_from_root(root)
        .ok()
        .and_then(|cfg| {
            cfg.plugins
                .into_iter()
                .find(|p| {
                    matches!(&p.identifier, hconfig::PluginIdentifier::Builtin(b) if b == "buildfile")
                })
                .map(|p| p.options)
        })
        .unwrap_or_default()
}

/// The indentation width (spaces per level) the formatter should use, from the
/// buildfile-provider config's `indent` option. Defaults to `DEFAULT_INDENT`.
pub fn build_file_indent_from_options(opts: &hplugin::config::Options) -> anyhow::Result<usize> {
    Ok(
        hplugin::config::decode_opt(opts, "buildfile provider", "indent")?
            .unwrap_or(DEFAULT_INDENT),
    )
}

/// Default indentation width when the config does not set `indent`.
pub const DEFAULT_INDENT: usize = 4;

/// Every file directly inside `dir` whose name matches one of `patterns`
/// (handles literal names like `BUILD` and globs like `*.BUILD`), sorted for
/// deterministic order. A package may have more than one BUILD file.
///
/// **Diverges from the build.** This reads `std::fs` directly and pattern-matches
/// a *lossy* name, where the engine's `find_build_files` goes through
/// [`CachedWalker`], which rejects a non-UTF-8 name outright. So a
/// `caf\xe9.BUILD` matches `*.BUILD` here (as `caf\u{FFFD}.BUILD`) and the
/// formatter and LSP would open a file the build hard-refuses to see. Its
/// callers are editor-side only, so this is a diagnosability trap rather than a
/// hash route — but it should be routed through the walker.
pub fn build_files_in_dir(dir: &Path, patterns: &[glob::Pattern]) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            let is_file = e.file_type().map(|t| t.is_file()).unwrap_or(false);
            is_file
                && patterns
                    .iter()
                    .any(|p| p.matches(&e.file_name().to_string_lossy()))
        })
        .map(|e| e.path())
        .collect();
    paths.sort();
    paths
}

pub struct Provider {
    pub root: std::path::PathBuf,
    pub build_file_patterns: Vec<glob::Pattern>,
    /// Directories pruned during the BUILD-file walk: engine skip dirs/globs plus
    /// this provider's own `skip` option. See [`hwalk::Ignore`].
    pub skip: Arc<Ignore>,
    /// Driver applied to targets that omit `driver` in their `target(...)` call.
    /// Set via the `defaultDriver` provider option. `None` means a target with no
    /// driver is an error.
    pub default_driver: Option<String>,
    /// Cache: pkg name → parsed BUILD file result. Avoids re-parsing the Starlark
    /// AST on every `list`/`get`/`probe` call for the same package (3+ calls per
    /// pkg in a typical run), and dedupes concurrent in-flight parses on the same
    /// pkg. A package that evaluated is kept for the lifetime of the provider. A
    /// failed one is kept only for the request that saw it ([`PkgEval::Failed`]):
    /// the next request evaluates the package again, so a long-lived engine
    /// sees a BUILD file once it is fixed.
    ///
    /// Every cache here lives for one invocation, and that is load-bearing: an
    /// evaluated package can contain targets a *plugin function* declared
    /// (`heph.<plugin>.<fn>(…)`), so its content depends on the code of that
    /// plugin — which may be upgraded — and not only on the BUILD
    /// files. Persist a package result across invocations and the declaring
    /// plugin's identity becomes part of that entry's key; keyed on BUILD
    /// content alone, an upgraded plugin's new declarations would never be seen.
    pub(crate) pkg_cache: Memoizer<String, Result<PkgEval, Arc<anyhow::Error>>>,
    /// The sorted workspace package list, walked once. Shared with every
    /// [`BuildFileLoader`] so `heph.core.packages()` reads the same list from any
    /// package's evaluation instead of re-walking the tree per call, and reused
    /// by [`Self::list_packages`] so there is exactly one walk and one order for
    /// the whole session.
    ///
    /// Built lazily by [`Self::packages`] rather than stored directly: the
    /// `Provider` is assembled with struct-update syntax (`..Self::default()`)
    /// and further mutated by [`Self::with_walker`], so a field initialized at
    /// construction time would capture the *defaults* of `root`/`patterns`/
    /// `skip`/`walker` rather than the configured values.
    ///
    /// [`BuildFileLoader`]: crate::pluginbuildfile::run_file::BuildFileLoader
    pub(crate) packages: OnceLock<Arc<PackageList>>,
    /// Sync cache: resolved BUILD-file path → parsed result. Populated during Starlark
    /// evaluation (both top-level `run_pkg` and transitive `load(...)` resolution share
    /// the same cache, so a file is parsed at most once per provider lifetime).
    pub(crate) file_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>>,
    /// What parsing each file gave the check targets' load walks, shared
    /// between all of them. Unlike `file_cache` it never outlives an edit.
    pub(crate) parsed_loads: Arc<ParsedLoads>,
    /// Sync cache: package directory → merged result across every matching BUILD file
    /// in that dir. Loaded once and reused by both `run_pkg` and `load("//pkg", ...)`.
    pub(crate) dir_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>>,
    /// Single-flights file evaluation so concurrently-evaluating packages that
    /// `load()` the same shared build-file helper evaluate it once between them.
    pub(crate) loads: Arc<crate::pluginbuildfile::run_file::LoadRegistry>,
    /// Where the `heph.<plugin>.<fn>` Starlark namespace comes from: the
    /// engine's function slot in production ([`Provider::with_functions`]), or a
    /// finished registry (the LSP, tests).
    pub(crate) functions: FunctionSource,
    /// Where `heph.types.<driver>.Kwargs` comes from: the engine's driver
    /// schema slot in production ([`Provider::with_drivers`]), or a fixed set.
    pub(crate) drivers: DriverSource,
    /// Lazily-built Starlark globals (built from `functions` and `drivers` on
    /// first eval),
    /// shared with every `BuildFileLoader` so the namespace is built at most once.
    pub(crate) globals: Arc<OnceLock<Globals>>,
    /// Shared cross-run filesystem-walk cache. The package-discovery walk reads
    /// directories through it, so an unchanged tree skips `readdir` entirely (a
    /// BUILD file's *contents* don't change the package set — that's handled by
    /// `pkg_cache`). Disabled until [`with_walker`] is called.
    ///
    /// [`with_walker`]: Provider::with_walker
    pub(crate) walker: Arc<CachedWalker>,
    /// The check targets (`build-lint-check`, `build-format-check`,
    /// `build-format`) and their options, or `None`: a provider built alone
    /// synthesizes nothing, since only [`plugin_parts`] also registers the
    /// drivers that run them.
    ///
    /// [`plugin_parts`]: crate::pluginbuildfile::plugin_parts
    pub(crate) checks: Option<ChecksOptions>,
    /// Where `list` records each check target a package's own target
    /// shadows (I2), for `heph validate`. Written only with the checks on.
    pub(crate) shadowed: ShadowedChecks,
}

impl Provider {
    /// Field defaults shared by the real constructors (which inject the
    /// memoizer's runtime) and the test-only `Default`.
    pub(crate) fn base(pkg_cache: Memoizer<String, Result<PkgEval, Arc<anyhow::Error>>>) -> Self {
        Self {
            root: std::path::PathBuf::from("/"),
            build_file_patterns: default_build_file_patterns(),
            skip: Arc::new(Ignore::default()),
            default_driver: None,
            pkg_cache,
            packages: OnceLock::new(),
            file_cache: Arc::new(Mutex::new(HashMap::new())),
            parsed_loads: Arc::default(),
            dir_cache: Arc::new(Mutex::new(HashMap::new())),
            loads: Arc::default(),
            functions: FunctionSource::default(),
            drivers: DriverSource::default(),
            globals: Arc::new(OnceLock::new()),
            walker: Arc::new(CachedWalker::disabled()),
            checks: None,
            shadowed: ShadowedChecks::default(),
        }
    }
}

/// Test-only: the memoizer needs a runtime handle, and struct-update tests
/// (`..Provider::default()`) have no natural place to inject one — a shared
/// static test runtime serves them. Production constructors take the handle
/// explicitly.
#[cfg(test)]
impl Default for Provider {
    fn default() -> Self {
        static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        let handle = RT
            .get_or_init(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("test runtime")
            })
            .handle()
            .clone();
        Self::base(Memoizer::with_tag_task("buildfile_pkg", handle))
    }
}

impl Provider {
    /// A buildfile provider registered with an engine: `functions` is that
    /// engine's slot (`PluginInit.functions`), from which the
    /// `heph.<plugin>.<fn>` namespace is read on the first evaluation.
    pub fn new(
        root: std::path::PathBuf,
        runtime: tokio::runtime::Handle,
        functions: Arc<FunctionSlot>,
    ) -> Self {
        Self {
            root,
            ..Self::base(Memoizer::with_tag_task("buildfile_pkg", runtime))
        }
        .with_functions(functions)
    }

    /// Read the `heph.<plugin>.<fn>` namespace from the engine's function
    /// slot. Every engine-registered buildfile provider takes this: the slot
    /// is read on the first evaluation, and reading it before the engine has
    /// sealed it is an error rather than an empty namespace.
    pub fn with_functions(mut self, slot: Arc<FunctionSlot>) -> Self {
        self.functions = FunctionSource::Engine(slot);
        self
    }

    /// Read the namespace from a finished registry the caller holds — for the
    /// LSP and for tests that run the provider without an engine.
    pub fn with_function_registry(mut self, registry: Arc<FunctionRegistry>) -> Self {
        self.functions = FunctionSource::Fixed(registry);
        self
    }

    /// Build `heph.types.<driver>.Kwargs` from `drivers`: the engine's slot
    /// (`PluginInit.drivers`) in production. Without it, no driver has one.
    pub fn with_drivers(mut self, drivers: DriverSource) -> Self {
        self.drivers = drivers;
        self
    }

    /// Use `walker` (the shared cross-run fs-walk cache) for package discovery, so
    /// an unchanged tree skips `readdir`. Without it the provider walks the tree
    /// live every run (the in-process package list only dedupes within a run).
    pub fn with_walker(mut self, walker: Arc<CachedWalker>) -> Self {
        self.walker = walker;
        // The package list binds to the walker it was built from, so a builder
        // call after one exists must discard it rather than leave a cell whose
        // contents no longer match the provider's configuration. Free: nothing
        // has been walked yet at any real call site.
        self.packages = OnceLock::new();
        self
    }

    /// List and resolve the three check targets in every package with a
    /// BUILD file. Only [`plugin_parts`](crate::pluginbuildfile::plugin_parts)
    /// calls this, beside registering the drivers that run them.
    pub(crate) fn with_checks(mut self, opts: ChecksOptions) -> Self {
        self.checks = Some(opts);
        self
    }

    /// Record shadowed check targets into `shadowed`, a handle the caller
    /// keeps (`heph validate` reads it).
    pub(crate) fn with_shadowed_checks(mut self, shadowed: ShadowedChecks) -> Self {
        self.shadowed = shadowed;
        self
    }

    /// The spec of check `kind` in `pkg`: the package's load walk, run off
    /// the async workers, then the kind's spec. The walk runs once per check
    /// target `get`, so three times per package when all three checks resolve,
    /// and sees every edit; only its parses are shared (`parsed_loads`).
    async fn check_spec(
        &self,
        addr: &Addr,
        kind: CheckKind,
        opts: ChecksOptions,
    ) -> anyhow::Result<TargetSpec> {
        let root = self.root.clone();
        let walker = Arc::clone(&self.walker);
        let parsed = Arc::clone(&self.parsed_loads);
        let patterns = self.build_file_patterns.clone();
        let pkg = addr.package.as_str().to_string();
        let walk =
            hcore::blocking::run(move || walk_package(&root, &walker, &parsed, &pkg, &patterns))
                .await
                .with_context(|| format!("walking the loads of //{}", addr.package.as_str()))?;
        match kind {
            CheckKind::LintCheck => {
                let registry = self
                    .functions
                    .registry()
                    .context("reading the `heph.<plugin>.<fn>` names for build-lint-check")?;
                let kwargs = self
                    .drivers
                    .kwargs()
                    .context("reading `heph.types.<driver>.Kwargs` for build-lint-check")?;
                // Only their digests reach the spec.
                let fns = registry.iter().map(|(p, f, _)| (p, f));
                targets::lint_spec(
                    addr.clone(),
                    &walk,
                    opts,
                    &self.build_file_patterns,
                    fns,
                    kwargs.digest(),
                )
            }
            kind => Ok(targets::format_spec(addr.clone(), kind, &walk, opts)),
        }
    }

    /// The shared, sorted package list, bound on first use to this provider's
    /// configured `root`/`patterns`/`skip`/`walker`.
    pub(crate) fn packages(&self) -> Arc<PackageList> {
        Arc::clone(self.packages.get_or_init(|| {
            Arc::new(PackageList::new(
                self.root.clone(),
                self.build_file_patterns.clone(),
                Arc::clone(&self.skip),
                Arc::clone(&self.walker),
            ))
        }))
    }

    pub fn from_options(
        root: std::path::PathBuf,
        skip_dirs: &[std::path::PathBuf],
        skip_globs: &[String],
        opts: &hplugin::config::Options,
        runtime: tokio::runtime::Handle,
    ) -> anyhow::Result<Self> {
        hplugin::config::deny_unknown(
            "buildfile provider",
            opts,
            &[
                "patterns",
                "skip",
                "defaultDriver",
                "indent",
                "requireTypeAnnotations",
            ],
        )?;
        let compiled = build_file_patterns_from_options(opts)?;
        // Engine-wide `fs.skip` globs are merged ahead of this provider's own
        // `skip` option so both prune the same workspace-relative paths.
        let mut globs = skip_globs.to_vec();
        let user_skip: Vec<String> =
            hplugin::config::decode_opt(opts, "buildfile provider", "skip")?.unwrap_or_default();
        globs.extend(user_skip);
        let skip = Ignore::new(skip_dirs, &globs)?;
        let default_driver: Option<String> =
            hplugin::config::decode_opt(opts, "buildfile provider", "defaultDriver")?;
        Ok(Self {
            root,
            build_file_patterns: compiled,
            skip: Arc::new(skip),
            default_driver,
            ..Self::base(Memoizer::with_tag_task("buildfile_pkg", runtime))
        })
    }
}

/// The workspace package list: one BUILD-file walk, **sorted**, computed at most
/// once and shared by every consumer.
///
/// # Why sorted
///
/// [`find_packages_sync`] accumulates into a `HashSet`, whose iteration order is
/// a function of a per-instance `RandomState` seed — it differs between two sets
/// in the same process, let alone between runs. That order was reaching the def
/// hash by two routes: `heph.core.packages()` hands its result straight to a
/// `target(...)` config value, and `Provider::list_packages` order carries
/// through `Engine::packages` → `Engine::query` → `pluginquery`'s `deps` →
/// `plugingroup`, which folds `deps` into its def hash in order. Sorting here is
/// therefore not a nicety, it is what makes the value safe to cache and share at
/// all — which is also why the raw `HashSet` never leaves this type. Ordering is
/// `String`'s byte-lexicographic compare and must stay that way: a
/// collation-aware compare would make `LC_COLLATE` an undeclared hash input.
///
/// # Why bound to its inputs
///
/// The cell is constructed from the `(root, patterns, skip, walker)` it will be
/// filled from, rather than exposing a `get_or_init(closure)`, so two callers
/// with different skip configuration can never race to fill one cell and have
/// the loser silently served the winner's list. The LSP in particular builds its
/// loaders with `Ignore::default()` (it prunes nothing) — a divergence that
/// predates this type; binding keeps it from becoming a *shared* wrong answer.
///
/// # Hash-input caveat
///
/// [`CachedWalker::read_dir`] revalidates a listing by directory **mtime only**,
/// so a tree mutated without bumping a directory's mtime yields a stale listing.
/// That was a performance property of the walker; because this list reaches the
/// def hash, here it is a correctness one — a stale list is a stale *definition*.
/// `HEPH_DEBUG_CACHED_WALKER=0` bypasses the cache and can likewise compute a
/// different def hash from the same tree.
///
/// # Unicode: names are taken byte-for-byte, deliberately
///
/// A package name is the directory name exactly as `readdir` returns it. heph
/// applies **no Unicode normalization**, and none is intended.
///
/// That is uniform on the supported targets: for one commit checked out by git
/// onto a local ext4/btrfs/APFS volume, `readdir` returns identical bytes on all
/// three, so the sorted list and its def hash are identical. APFS is
/// normalization-*preserving* (an NFD directory name reads back as NFD); it is
/// only *lookup* that is normalization- and case-insensitive, which is a
/// property of address resolution, not of this list. Legacy HFS+ *does*
/// normalize to NFD on store, and so do some network and container-VM mounts —
/// those produce a **different** def hash, which is a cache miss and never a
/// wrong artifact, because every file input is content-hashed independently.
///
/// Normalizing here would be worse, not better: on a byte-preserving filesystem
/// a tree can legitimately hold both the NFC and the NFD spelling as two
/// distinct package directories, and folding them to one name would silently
/// merge two packages — trading a cache miss on an exotic mount for a name
/// collision on a supported one. It would also re-key every target of every
/// workspace with a non-ASCII package name.
pub(crate) struct PackageList {
    root: PathBuf,
    patterns: Vec<glob::Pattern>,
    skip: Arc<Ignore>,
    walker: Arc<CachedWalker>,
    cell: OnceCell<Arc<Vec<String>>>,
}

impl PackageList {
    pub(crate) fn new(
        root: PathBuf,
        patterns: Vec<glob::Pattern>,
        skip: Arc<Ignore>,
        walker: Arc<CachedWalker>,
    ) -> Self {
        Self {
            root,
            patterns,
            skip,
            walker,
            cell: OnceCell::new(),
        }
    }

    /// The already-walked list, if there is one. Lets an async caller skip the
    /// blocking-pool round-trip in the common case without duplicating the cache.
    pub(crate) fn cached(&self) -> Option<Arc<Vec<String>>> {
        self.cell.get().cloned()
    }

    /// The sorted package list, walking the tree on the first call and serving
    /// the same `Arc` afterwards.
    ///
    /// The layout is treated as fixed for this cell's lifetime — the same
    /// assumption `pkg_cache` makes about BUILD file contents. That *removes* a
    /// non-determinism (without it, two packages evaluated in one run can observe
    /// different package sets — a codegen target writing into the tree between
    /// them — so a def hash could depend on evaluation order) at the cost of a
    /// visible semantic change: a package that appears mid-run stays invisible
    /// for the rest of it. The bound that makes this safe is that a provider
    /// lives for one CLI invocation; a long-lived engine (a daemon, a watch mode)
    /// would have to revisit it.
    ///
    /// `get_or_try_init` is a blocking single-flight: concurrent callers park,
    /// exactly one walk runs, and the steady state is a lock-free read. A failed
    /// walk is **not** cached — the cell stays empty and the next caller retries.
    /// That is deliberately unlike `pkg_cache`, which keeps a failed evaluation
    /// for the rest of its request; a `readdir` failure is a transient
    /// environment fault, not a fact about the workspace.
    pub(crate) fn get(&self) -> anyhow::Result<Arc<Vec<String>>> {
        self.cell
            .get_or_try_init(|| {
                // The walk prunes through the infallible `prune_dir`; a skip
                // set that cannot compile must fail here, not prune nothing.
                self.skip.ensure_compiled()?;
                let mut set = std::collections::HashSet::new();
                find_packages_sync(
                    &self.walker,
                    &self.root,
                    &self.root,
                    &self.patterns,
                    &self.skip,
                    &mut set,
                )
                .with_context(|| format!("walking {} for the package list", self.root.display()))?;
                let mut pkgs: Vec<String> = set.into_iter().collect();
                // Non-negotiable: see the type doc. Dropping this returns
                // `HashSet` iteration order into the def hash.
                pkgs.sort_unstable();
                anyhow::Ok(Arc::new(pkgs))
            })
            .cloned()
    }
}

/// Recursively discover packages under `path`, reading each directory through
/// the shared [`CachedWalker`] (so an unchanged tree skips `readdir`). Filtering
/// (build-file pattern, skip-dir pruning) is applied here.
///
/// Private on purpose — go through [`PackageList`], which owns the sort the def
/// hash depends on.
fn find_packages_sync(
    walker: &CachedWalker,
    path: &std::path::Path,
    root: &std::path::Path,
    patterns: &[glob::Pattern],
    skip: &Ignore,
    packages: &mut std::collections::HashSet<String>,
) -> anyhow::Result<()> {
    let listing = walker.read_dir(path)?;
    let mut has_build_file = false;
    for entry in &listing.entries {
        match entry.kind {
            // A symlinked BUILD file is not evidence of a package: `find_build_files`
            // (run_file.rs) deliberately excludes symlinks when it later reads this
            // package's build files, so counting one here would list a package that
            // resolves zero targets when actually loaded.
            hwalk::EntryKind::File => {
                if patterns.iter().any(|p| p.matches(&entry.name)) {
                    has_build_file = true;
                }
            }
            hwalk::EntryKind::Symlink => {}
            hwalk::EntryKind::Dir => {
                let entry_path = path.join(&entry.name);
                let rel = entry_path.strip_prefix(root).unwrap_or(&entry_path);
                if skip.prune_dir(&entry_path, rel) {
                    continue;
                }
                find_packages_sync(walker, &entry_path, root, patterns, skip, packages)?;
            }
            hwalk::EntryKind::Other => {}
        }
    }

    if has_build_file {
        let mut current = path;
        while let Ok(rel) = current.strip_prefix(root) {
            // `to_str`, never `to_string_lossy`: this string is a package name,
            // and the sorted package list is a def-hash input. A lossy render
            // would fold `x\xffy` and `x\xfey` into one `x\u{FFFD}y` package and
            // hash two different trees the same. `CachedWalker::read_dir` already
            // refuses a non-UTF-8 entry name, and every component below `root`
            // comes from it, so this holds today — the check keeps it from
            // becoming a silent assumption if that ever changes.
            let pkg_name = rel
                .to_str()
                .with_context(|| {
                    format!(
                        "package directory name is not valid UTF-8: '{}'",
                        current.display()
                    )
                })?
                .to_string();
            packages.insert(pkg_name);

            if let Some(parent) = current.parent() {
                current = parent;
            } else {
                break;
            }
        }
    }

    Ok(())
}

impl EProvider for Provider {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "buildfile".to_string(),
        })
    }

    fn list<'a>(
        &'a self,
        req: ListRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        Box::pin(async move {
            // A package inside a skipped subtree lists nothing — matching what the
            // package walk would have surfaced.
            if self
                .skip
                .try_prunes_package(&self.root, std::path::Path::new(req.package.as_str()))?
            {
                return Ok(Box::new(std::iter::empty())
                    as Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>);
            }
            let res = self
                .run_pkg_for(req.package.as_str(), &req.request_id)
                .await?;

            // The check targets, in every package with a BUILD file, but for
            // one a target of the package shadows (I2): that name is listed
            // once, as the user's, and recorded for `heph validate`.
            let mut checks = Vec::new();
            if self.checks.is_some() && res.has_build_file {
                let shadowed = targets::shadowed(res.targets().iter().map(|t| t.name.as_str()));
                self.shadowed.record(
                    req.package.as_str(),
                    targets::shadowed_checks(
                        &self.root,
                        &req.package,
                        res.targets()
                            .iter()
                            .map(|t| (t.name.as_str(), t.provenance.as_slice())),
                    ),
                );
                checks.extend(
                    CheckKind::ALL
                        .into_iter()
                        .filter(|k| !shadowed.contains(k.name()))
                        .map(|k| {
                            Ok(ListResponse::with_facts(
                                Addr::new(
                                    req.package.clone(),
                                    k.name().to_string(),
                                    Default::default(),
                                ),
                                k.facts(),
                            ))
                        }),
                );
            }

            let items: Vec<anyhow::Result<ListResponse>> = res
                .targets()
                .iter()
                // The package is already evaluated, so the labels and driver
                // `get` will return cost nothing to report here — the driver
                // through the same `defaultDriver` fallback `get` applies.
                // `has_codegen` stays unknown: only the driver's `parse` knows
                // which outputs are codegen, and a wrong `false` would be a
                // listed No that drops a codegen dep from a `tree_output`
                // query.
                .map(|p| {
                    // The attach hint and family are the meta `get` returns,
                    // already checked: an empty hint is "no attach entries".
                    let mut facts = ListedFacts::default()
                        .with_labels(p.labels.iter().cloned())
                        .with_attach_hint(
                            p.meta
                                .as_deref()
                                .map(TargetMeta::attach_hint)
                                .unwrap_or_default(),
                        )
                        .with_family(p.meta.as_deref().is_some_and(TargetMeta::is_family));
                    let driver = if p.driver.is_empty() {
                        self.default_driver.as_deref()
                    } else {
                        Some(p.driver.as_str())
                    };
                    if let Some(driver) = driver {
                        facts = facts.with_driver(driver);
                    }
                    Ok(ListResponse::with_facts(
                        Addr::new(req.package.clone(), p.name.clone(), Default::default()),
                        facts,
                    ))
                })
                .chain(checks)
                .collect();

            Ok(Box::new(items.into_iter())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                >)
        })
    }

    fn list_packages<'a>(
        &'a self,
        _req: ListPackagesRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        Box::pin(async move {
            // The same sorted cell `heph.core.packages()` reads: one walk, one
            // order, one error policy for the whole session. `PackageList` is its
            // own single-flight, so no memoizer is needed in front of it.
            let list = self.packages();
            let packages = match list.cached() {
                // Already walked: a lock-free read, not worth a pool round-trip.
                Some(packages) => packages,
                // The walk is a synchronous recursive `readdir` of the workspace
                // — never on a runtime worker. It reads dirs through the shared
                // walker, so an unchanged tree comes from the cross-run fswalk
                // cache.
                None => hcore::blocking::run(move || list.get()).await?,
            };

            let items: Vec<anyhow::Result<ListPackageResponse>> = packages
                .iter()
                .map(|p| {
                    Ok(ListPackageResponse {
                        pkg: PkgBuf::from(p.as_str()),
                    })
                })
                .collect();

            Ok(Box::new(items.into_iter())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                >)
        })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            // A target inside a skipped subtree does not resolve — including one
            // under a `.heph*` dir, a name reserved for heph's own state. A plain
            // `NotFound` rather than an error naming the reason: `NotFound` is
            // what lets the next provider answer the address.
            if self
                .skip
                .try_prunes_package(&self.root, std::path::Path::new(req.addr.package.as_str()))
                .map_err(GetError::Other)?
            {
                return Err(NotFound);
            }
            let res = self
                .run_pkg_for(req.addr.package.as_str(), &req.request_id)
                .await
                .map_err(|e: anyhow::Error| GetError::Other(e))?;

            if let Some(p) = res.target(&req.addr.name) {
                let driver = if p.driver.is_empty() {
                    self.default_driver.clone().ok_or_else(|| {
                        GetError::Other(anyhow::anyhow!(
                            "target {} has no driver and no defaultDriver is configured for the buildfile provider",
                            req.addr.format()
                        ))
                    })?
                } else {
                    p.driver.clone()
                };
                return Ok(GetResponse::with_meta(
                    TargetSpec {
                        addr: req.addr.clone(),
                        driver,
                        config: p.config.clone(),
                        labels: p.labels.clone(),
                        transitive: p.transitive.clone(),
                        approval: p.approval.clone(),
                        source: p.site.source.clone(),
                    },
                    // Beside the spec, never in it (I1).
                    p.meta.clone(),
                ));
            }

            // No target of the package has the name, so a check's name is
            // the check (a user target with it was answered above, I2). The
            // package was evaluated first: a BUILD file that fails to
            // evaluate fails `get` of a check with its error.
            if let (Some(opts), Some(kind)) = (self.checks, CheckKind::from_name(&req.addr.name))
                && req.addr.args.is_empty()
                && res.has_build_file
            {
                let target_spec = self
                    .check_spec(&req.addr, kind, opts)
                    .await
                    .map_err(GetError::Other)?;
                return Ok(GetResponse::new(target_spec));
            }

            Err(NotFound)
        })
    }

    fn probe<'a>(
        &'a self,
        req: ProbeRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async move {
            let res = self
                .run_pkg_for(req.package.as_str(), &req.request_id)
                .await?;

            Ok(ProbeResponse {
                states: res
                    .states
                    .iter()
                    .map(|p| State {
                        package: req.package.clone(),
                        provider: p.provider.clone(),
                        state: p.args.clone(),
                    })
                    .collect(),
            })
        })
    }

    /// The file parsed again, never evaluated, and only when its text is the
    /// text the spec was evaluated from (the digest evaluation recorded): a
    /// spec's config keys are its `target()` call's keyword arguments, so an
    /// option is found by name.
    fn source_index(&self, file: &str) -> Option<Arc<dyn hplugin::provider::SourceIndex>> {
        Some(crate::pluginbuildfile::source_index::index(
            &self.root, file,
        ))
    }
}

/// Where a buildfile provider reads the `heph.<plugin>.<fn>` namespace from.
#[derive(Clone)]
pub enum FunctionSource {
    /// The engine's slot, resolved on the first evaluation. An error before
    /// the engine seals it — never an empty namespace cached for the
    /// provider's life.
    Engine(Arc<FunctionSlot>),
    /// A finished registry the caller holds: the LSP, tests.
    Fixed(Arc<FunctionRegistry>),
}

impl Default for FunctionSource {
    /// No functions at all: a provider built without an engine. Every
    /// `heph.<plugin>` reference then fails as an unknown plugin, naming
    /// `heph inspect functions` — loudly, never as a silently empty value.
    fn default() -> Self {
        Self::Fixed(Arc::default())
    }
}

impl FunctionSource {
    pub(crate) fn registry(&self) -> anyhow::Result<Arc<FunctionRegistry>> {
        match self {
            Self::Engine(slot) => slot.get(),
            Self::Fixed(registry) => Ok(Arc::clone(registry)),
        }
    }
}

/// Where a buildfile provider reads the registered drivers' schemas from, and
/// the `heph.types.<driver>.Kwargs` built from them: once per source, shared
/// by every clone (the provider and the lint driver), since every file's
/// evaluation and every lint run reads them.
#[derive(Clone, Debug)]
pub struct DriverSource {
    /// The engine's slot (`PluginInit.drivers`), or one sealed with a fixed
    /// set (the LSP, tests).
    slot: Arc<DriverSchemaSlot>,
    kwargs: Arc<OnceLock<Arc<DriverKwargs>>>,
}

impl Default for DriverSource {
    /// No drivers: every `heph.types.<driver>` fails as an unknown driver,
    /// naming that none is registered.
    fn default() -> Self {
        Self::fixed(DriverSchemas::new())
    }
}

impl DriverSource {
    /// The engine's slot, read on first use: an error before the engine
    /// seals it, never an empty set cached for the provider's life.
    pub fn engine(slot: Arc<DriverSchemaSlot>) -> Self {
        Self {
            slot,
            kwargs: Arc::default(),
        }
    }

    /// A fixed set of schemas, for callers without an engine.
    pub fn fixed(schemas: DriverSchemas) -> Self {
        Self::engine(DriverSchemaSlot::sealed(schemas))
    }

    /// Every driver's `Kwargs`, built on the first call. Never blocks on
    /// anything but that first build.
    pub(crate) fn kwargs(&self) -> anyhow::Result<Arc<DriverKwargs>> {
        if let Some(k) = self.kwargs.get() {
            return Ok(Arc::clone(k));
        }
        let schemas = self.slot.get()?;
        Ok(Arc::clone(self.kwargs.get_or_init(|| {
            Arc::new(DriverKwargs::from_schemas(&schemas))
        })))
    }
}

#[cfg(test)]
mod tests {
    /// Handle for sync tests constructing the provider: one shared runtime,
    /// built on first use.
    fn test_runtime() -> tokio::runtime::Handle {
        static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
        RT.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("test runtime")
        })
        .handle()
        .clone()
    }

    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hmodel::htaddr::parse_addr;
    use hplugin::config::Options;
    use hplugin::provider::GetRequest;
    use std::fs;
    use tempfile::tempdir;

    /// A source over an unsealed slot errs, and the error is not cached: the
    /// same source (and every clone of it) builds the `Kwargs` once sealed.
    #[test]
    fn driver_source_read_before_seal() {
        let slot = DriverSchemaSlot::new();
        let source = DriverSource::engine(Arc::clone(&slot));
        let clone = source.clone();
        let err = source.kwargs().expect_err("unsealed");
        assert!(
            format!("{err:#}").contains("before every plugin was registered"),
            "{err:#}"
        );
        assert!(source.kwargs.get().is_none(), "nothing cached");
        let schemas = crate::pluginbuildfile::types::tests::test_schemas();
        slot.seal_with(|| schemas);
        let k = source.kwargs().expect("sealed");
        assert!(k.at(&["bash"]).is_some());
        assert!(
            Arc::ptr_eq(&k, &clone.kwargs().expect("sealed")),
            "built once, shared by clones"
        );
    }

    /// `Provider::list_packages` and the `heph.core.packages()` builtin are one
    /// list in one order.
    ///
    /// Both orders reach a def hash: the builtin's through the calling target's
    /// config, and `list_packages`' through `Engine::packages` → `Engine::query`
    /// → `pluginquery`'s `deps` → `plugingroup`, which folds `deps` into its def
    /// hash in order. Before they shared [`PackageList`], `list_packages` handed
    /// back raw `HashSet` iteration order, so a cold-cache run computed a
    /// different group def hash — and a different `LIST_*` file line order inside
    /// the sandbox — every time, from a byte-identical tree.
    ///
    /// Deliberately does **not** sort the result before comparing: coming out
    /// sorted is the property under test.
    #[tokio::test]
    async fn test_list_packages_is_sorted_and_agrees_with_the_starlark_builtin() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        // Names whose creation order is not their sorted order, and enough of
        // them that a `HashSet` matching sorted order by chance is not a concern.
        let names = ["zeta", "alpha", "mid/x", "beta", "mid/a", "gamma", "mid"];
        for p in names {
            let d = root.join(p);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("BUILD"), "").unwrap();
        }
        fs::write(
            root.join("BUILD"),
            r#"target(name = "t", driver = "d", pkgs = heph.core.packages("//..."))"#,
        )
        .unwrap();

        let provider = Provider {
            root: root.to_path_buf(),
            ..Provider::default()
        };

        let ctoken = StdCancellationToken::new();
        let listed: Vec<String> = provider
            .list_packages(
                ListPackagesRequest {
                    prefix: PkgBuf::from(""),
                },
                &ctoken,
            )
            .await
            .unwrap()
            .map(|r| r.unwrap().pkg.to_string())
            .collect();

        let mut expected: Vec<String> = names.iter().map(|p| p.to_string()).collect();
        expected.push(String::new()); // the root package, from the ancestor walk
        expected.sort();
        assert_eq!(listed, expected);

        let result = provider.run_pkg("").await.expect("eval root package");
        let from_builtin: Vec<String> = match result.targets()[0].config.get("pkgs").unwrap() {
            hcore::htvalue::Value::List(v) => v
                .iter()
                .map(|e| match e {
                    hcore::htvalue::Value::String(s) => s.clone(),
                    other => panic!("expected string pkg, got {other:?}"),
                })
                .collect(),
            other => panic!("expected pkgs list, got {other:?}"),
        };
        assert_eq!(from_builtin, listed);
    }

    /// Package discovery is cached across runs through the shared walker: a fresh
    /// provider sharing the fswalk db reuses the discovered set for an unchanged
    /// tree, and a newly-added package (which bumps a recorded dir's mtime) is
    /// re-discovered.
    #[tokio::test]
    async fn test_list_packages_cross_run_cache() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        // fswalk db outside the walked tree (in production it's under pruned
        // home), so its writes don't bump the discovered dirs' mtimes.
        let dbdir = tempdir().unwrap();
        let db = dbdir.path().join("fswalk.db");
        fs::write(root.join("BUILD"), "").unwrap();
        let a = root.join("a");
        fs::create_dir_all(&a).unwrap();
        fs::write(a.join("BUILD"), "").unwrap();

        let list = |p: Provider| async move {
            let ctoken = StdCancellationToken::new();
            let res = p
                .list_packages(
                    ListPackagesRequest {
                        prefix: PkgBuf::from(""),
                    },
                    &ctoken,
                )
                .await
                .unwrap();
            // Drop the always-present synthetic LSP package; this test covers the
            // filesystem walk.
            let mut v: Vec<String> = res.map(|r| r.unwrap().pkg.to_string()).collect();
            v.sort();
            v
        };
        let provider = || {
            Provider {
                root: root.to_path_buf(),
                ..Provider::default()
            }
            .with_walker(Arc::new(CachedWalker::open(&db)))
        };

        assert_eq!(
            list(provider()).await,
            vec!["".to_string(), "a".to_string()]
        );

        // Fresh provider sharing the walker db (new run) → same set, served from
        // the cross-run readdir cache for the unchanged tree.
        assert_eq!(
            list(provider()).await,
            vec!["".to_string(), "a".to_string()]
        );

        // Add a new package; bump root mtime so the recorded dir invalidates.
        let b = root.join("b");
        fs::create_dir_all(&b).unwrap();
        fs::write(b.join("BUILD"), "").unwrap();
        std::fs::File::open(root)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(7200))
            .unwrap();

        assert_eq!(
            list(provider()).await,
            vec!["".to_string(), "a".to_string(), "b".to_string()],
            "a newly-added package is re-discovered"
        );
    }

    /// A symlinked BUILD file is not a build file to `find_build_files` (run_file.rs
    /// deliberately mirrors the prior `file_type().is_file()`), so `list_packages`
    /// must not count it as package evidence either — otherwise a symlinked-BUILD
    /// package appears in `heph query` but resolves zero targets when loaded.
    #[tokio::test]
    async fn test_list_packages_excludes_symlink_only_build_file() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        fs::write(root.join("real.BUILD"), "").unwrap();

        let pkg_dir = root.join("linked");
        fs::create_dir_all(&pkg_dir).unwrap();
        std::os::unix::fs::symlink(root.join("real.BUILD"), pkg_dir.join("BUILD")).unwrap();

        let provider = Provider {
            root: root.to_path_buf(),
            ..Provider::default()
        };
        let ctoken = StdCancellationToken::new();
        let listed: Vec<String> = provider
            .list_packages(
                ListPackagesRequest {
                    prefix: PkgBuf::from(""),
                },
                &ctoken,
            )
            .await
            .unwrap()
            .map(|r| r.unwrap().pkg.to_string())
            .collect();
        assert!(
            !listed.contains(&"linked".to_string()),
            "symlinked-BUILD package must not be listed: {listed:?}"
        );

        // Consistent with the listing: actually loading the package (as
        // `find_build_files` would for evaluation) finds no build files either.
        let result = provider.run_pkg("linked").await.expect("eval package");
        assert!(result.targets().is_empty(), "{:?}", result.targets());
    }

    #[test]
    fn from_options_defaults_to_build() {
        let dir = tempdir().expect("tempdir");
        let p = Provider::from_options(
            dir.path().to_path_buf(),
            &[],
            &[],
            &Options::new(),
            test_runtime(),
        )
        .expect("from_options");
        let names: Vec<&str> = p.build_file_patterns.iter().map(|p| p.as_str()).collect();
        assert_eq!(names, vec!["BUILD", "*.BUILD"]);
    }

    #[test]
    fn from_options_reads_patterns() {
        let dir = tempdir().expect("tempdir");
        let mut opts = Options::new();
        opts.insert(
            "patterns".to_string(),
            serde_yaml::from_str("[BUILD2, \"*.BUILD2\"]").expect("yaml"),
        );
        let p = Provider::from_options(dir.path().to_path_buf(), &[], &[], &opts, test_runtime())
            .expect("from_options");
        let names: Vec<&str> = p.build_file_patterns.iter().map(|p| p.as_str()).collect();
        assert_eq!(names, vec!["BUILD2", "*.BUILD2"]);
    }

    #[test]
    fn from_options_rejects_invalid_glob() {
        let dir = tempdir().expect("tempdir");
        let mut opts = Options::new();
        opts.insert(
            "patterns".to_string(),
            serde_yaml::from_str("[\"[bad\"]").expect("yaml"),
        );
        let err = Provider::from_options(dir.path().to_path_buf(), &[], &[], &opts, test_runtime())
            .err()
            .expect("must error");
        assert!(err.to_string().contains("[bad"), "{err}");
    }

    #[test]
    fn from_options_rejects_unknown_key() {
        let dir = tempdir().expect("tempdir");
        let mut opts = Options::new();
        opts.insert("bogus".to_string(), serde_yaml::Value::Bool(true));
        let err = Provider::from_options(dir.path().to_path_buf(), &[], &[], &opts, test_runtime())
            .err()
            .expect("must error");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn default_patterns_include_dot_build() {
        let names: Vec<String> = default_build_file_patterns()
            .iter()
            .map(|p| p.as_str().to_string())
            .collect();
        assert_eq!(names, vec!["BUILD", "*.BUILD"]);
    }

    #[test]
    fn build_files_in_dir_matches_literal_and_glob_sorted() {
        let dir = tempdir().expect("tempdir");
        for name in ["BUILD", "lib.BUILD", "app.BUILD", "notes.txt", "BUILD.bak"] {
            std::fs::write(dir.path().join(name), "").expect("write");
        }
        let patterns = default_build_file_patterns();
        let found: Vec<String> = build_files_in_dir(dir.path(), &patterns)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        // `*.BUILD` matches `lib.BUILD`/`app.BUILD` but not `BUILD.bak` or `.txt`;
        // results are sorted.
        assert_eq!(found, vec!["BUILD", "app.BUILD", "lib.BUILD"]);
    }

    #[test]
    fn format_settings_resolve_reads_config() {
        let dir = tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join(".hephconfig2"),
            "plugins:\n  - builtin: buildfile\n    options:\n      patterns: [BUILD, \"*.star\"]\n      indent: 4\n",
        )
        .expect("write config");
        let settings = FormatSettings::resolve(Some(dir.path()));
        assert_eq!(settings.indent, 4);
        let names: Vec<&str> = settings.patterns.iter().map(|p| p.as_str()).collect();
        assert_eq!(names, vec!["BUILD", "*.star"]);
    }

    #[test]
    fn format_settings_resolve_none_uses_defaults() {
        let settings = FormatSettings::resolve(None);
        assert_eq!(settings.indent, DEFAULT_INDENT);
        let names: Vec<&str> = settings.patterns.iter().map(|p| p.as_str()).collect();
        assert_eq!(names, vec!["BUILD", "*.BUILD"]);
    }

    #[test]
    fn indent_option_defaults_then_reads() {
        let empty = Options::new();
        assert_eq!(
            build_file_indent_from_options(&empty).expect("indent"),
            DEFAULT_INDENT
        );

        let mut opts = Options::new();
        opts.insert(
            "indent".to_string(),
            serde_yaml::from_str("4").expect("yaml"),
        );
        assert_eq!(build_file_indent_from_options(&opts).expect("indent"), 4);
    }

    #[test]
    fn from_options_rejects_wrong_type() {
        let dir = tempdir().expect("tempdir");
        let mut opts = Options::new();
        opts.insert(
            "patterns".to_string(),
            serde_yaml::Value::String("not a list".to_string()),
        );
        let err = Provider::from_options(dir.path().to_path_buf(), &[], &[], &opts, test_runtime())
            .err()
            .expect("must error");
        assert!(err.to_string().contains("patterns"), "{err}");
    }

    struct NoopExecutor;
    impl hplugin::provider::ProviderExecutor for NoopExecutor {
        fn result<'a>(
            &'a self,
            _addr: &'a Addr,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Arc<hplugin::eresult::EResult>>>
        {
            Box::pin(async { anyhow::bail!("noop") })
        }

        fn query<'a>(
            &'a self,
            _m: &'a hmodel::htmatcher::Matcher,
            _extra_skip: &'a [String],
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
            Box::pin(async { anyhow::bail!("noop") })
        }
    }

    fn get_req(pkg: &str, name: &str) -> GetRequest {
        GetRequest {
            request_id: "test".to_string(),
            addr: Addr::new(PkgBuf::from(pkg), name.to_string(), Default::default()),
            states: vec![],
            executor: Arc::new(NoopExecutor),
        }
    }

    #[test]
    fn from_options_reads_default_driver() {
        let dir = tempdir().expect("tempdir");
        let mut opts = Options::new();
        opts.insert(
            "defaultDriver".to_string(),
            serde_yaml::Value::String("exec".to_string()),
        );
        let p = Provider::from_options(dir.path().to_path_buf(), &[], &[], &opts, test_runtime())
            .expect("from_options");
        assert_eq!(p.default_driver.as_deref(), Some("exec"));
    }

    #[test]
    fn from_options_default_driver_absent_is_none() {
        let dir = tempdir().expect("tempdir");
        let p = Provider::from_options(
            dir.path().to_path_buf(),
            &[],
            &[],
            &Options::new(),
            test_runtime(),
        )
        .expect("from_options");
        assert!(p.default_driver.is_none());
    }

    #[tokio::test]
    async fn get_applies_default_driver_when_omitted() {
        let tmp_dir = tempdir().unwrap();
        let pkg_path = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg_path).unwrap();
        fs::write(pkg_path.join("BUILD"), r#"target(name = "t")"#).unwrap();

        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            default_driver: Some("exec".to_string()),
            ..Provider::default()
        };

        let ctoken = StdCancellationToken::new();
        let res = provider.get(get_req("p", "t"), &ctoken).await.expect("get");
        assert_eq!(res.target_spec.driver, "exec");
    }

    /// D3: a spec reports where it was declared, as a workspace-relative file
    /// and the declaring call's span: the BUILD file's own `target()` call, or
    /// the `target()` call inside the loaded file a macro made it in. A file's
    /// specs share one file `Arc`.
    #[tokio::test]
    async fn get_reports_the_declaring_call() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        fs::create_dir_all(root.join("p")).unwrap();
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(
            root.join("lib/defs.star"),
            "def mk(name):\n    target(\n        name = name,\n    )\n",
        )
        .unwrap();
        fs::write(
            root.join("p/BUILD"),
            "load(\"//lib/defs.star\", \"mk\")\n\ntarget(name = \"a\")\n  # pad\ntarget(\n    name = \"b\",\n)\nmk(\"m\")\n",
        )
        .unwrap();
        let provider = Provider {
            root: root.to_path_buf(),
            default_driver: Some("exec".to_string()),
            ..Provider::default()
        };
        let ctoken = StdCancellationToken::new();
        let source = |name: &'static str| {
            let provider = &provider;
            let ctoken = &ctoken;
            async move {
                provider
                    .get(get_req("p", name), ctoken)
                    .await
                    .expect("get")
                    .target_spec
                    .source
                    .unwrap_or_else(|| panic!("{name} has a source"))
            }
        };
        let (a, b, m) = (source("a").await, source("b").await, source("m").await);
        let span = |s: &hplugin::provider::SpecSource| {
            let c = s.call();
            (c.start_line, c.start_col, c.end_line, c.end_col)
        };
        assert_eq!((a.file(), span(&a)), ("p/BUILD", (3, 1, 3, 19)));
        assert_eq!((b.file(), span(&b)), ("p/BUILD", (5, 1, 7, 2)));
        assert_eq!((m.file(), span(&m)), ("lib/defs.star", (2, 5, 4, 6)));
        assert!(Arc::ptr_eq(a.file_arc(), b.file_arc()), "one Arc per file");
    }

    #[tokio::test]
    async fn get_explicit_driver_overrides_default() {
        let tmp_dir = tempdir().unwrap();
        let pkg_path = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg_path).unwrap();
        fs::write(
            pkg_path.join("BUILD"),
            r#"target(name = "t", driver = "bash")"#,
        )
        .unwrap();

        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            default_driver: Some("exec".to_string()),
            ..Provider::default()
        };

        let ctoken = StdCancellationToken::new();
        let res = provider.get(get_req("p", "t"), &ctoken).await.expect("get");
        assert_eq!(res.target_spec.driver, "bash");
    }

    #[tokio::test]
    async fn get_errors_when_no_driver_and_no_default() {
        let tmp_dir = tempdir().unwrap();
        let pkg_path = tmp_dir.path().join("p");
        fs::create_dir_all(&pkg_path).unwrap();
        fs::write(pkg_path.join("BUILD"), r#"target(name = "t")"#).unwrap();

        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            ..Provider::default()
        };

        let ctoken = StdCancellationToken::new();
        let err = provider
            .get(get_req("p", "t"), &ctoken)
            .await
            .err()
            .expect("must error");
        let msg = format!("{err:?}");
        assert!(msg.contains("no driver"), "{msg}");
    }

    /// A leftover home from an older default (`.heph3`) is not the current home,
    /// so the exact-path skip misses it; its staged `BUILD` files must still not
    /// become packages — `heph.core.packages()` would carry them into a def hash.
    #[tokio::test]
    async fn list_packages_skips_a_leftover_heph_dir_by_name() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        fs::write(root.join("BUILD"), "").unwrap();
        let staged = root.join(".heph3").join("stage").join("x");
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("BUILD"), "").unwrap();

        // Only the *current* home is an exact-path skip.
        let provider = Provider::from_options(
            root.to_path_buf(),
            &[root.join(".heph")],
            &[],
            &Options::new(),
            test_runtime(),
        )
        .expect("provider");

        let ctoken = StdCancellationToken::new();
        let res = provider
            .list_packages(
                ListPackagesRequest {
                    prefix: PkgBuf::from(""),
                },
                &ctoken,
            )
            .await
            .unwrap();
        let packages: Vec<String> = res.map(|r| r.unwrap().pkg.to_string()).collect();
        assert_eq!(packages, vec!["".to_string()], "{packages:?}");
    }

    #[tokio::test]
    async fn list_packages_skips_core_dirs_and_globs() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        // root/BUILD, root/.heph3/BUILD (core skip), root/vendor/BUILD (glob skip),
        // root/src/BUILD (kept).
        fs::write(root.join("BUILD"), "").unwrap();
        let heph = root.join(".heph3");
        fs::create_dir_all(&heph).unwrap();
        fs::write(heph.join("BUILD"), "").unwrap();
        let vendor = root.join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        fs::write(vendor.join("BUILD"), "").unwrap();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("BUILD"), "").unwrap();

        let mut opts = Options::new();
        opts.insert(
            "skip".to_string(),
            serde_yaml::from_str("[vendor]").expect("yaml"),
        );
        let provider = Provider::from_options(
            root.to_path_buf(),
            &[heph.clone()],
            &[],
            &opts,
            test_runtime(),
        )
        .expect("provider");

        let ctoken = StdCancellationToken::new();
        let res = provider
            .list_packages(
                ListPackagesRequest {
                    prefix: PkgBuf::from(""),
                },
                &ctoken,
            )
            .await
            .unwrap();
        let packages: Vec<String> = res.map(|r| r.unwrap().pkg.to_string()).collect();

        assert!(packages.contains(&"".to_string()));
        assert!(packages.contains(&"src".to_string()));
        assert!(
            !packages.contains(&".heph3".to_string()),
            "core dir not pruned"
        );
        assert!(!packages.contains(&"vendor".to_string()), "glob not pruned");
    }

    #[tokio::test]
    async fn list_packages_skips_engine_skip_dirs() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        fs::write(root.join("BUILD"), "").unwrap();
        let vendor = root.join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        fs::write(vendor.join("BUILD"), "").unwrap();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("BUILD"), "").unwrap();

        // `vendor` comes in as an engine skip dir (the resolved `fs.skip`), not
        // the provider's own `skip` option — proving the engine threads it in.
        let provider = Provider::from_options(
            root.to_path_buf(),
            &[vendor.clone()],
            &[],
            &Options::new(),
            test_runtime(),
        )
        .expect("provider");

        let ctoken = StdCancellationToken::new();
        let res = provider
            .list_packages(
                ListPackagesRequest {
                    prefix: PkgBuf::from(""),
                },
                &ctoken,
            )
            .await
            .unwrap();
        let packages: Vec<String> = res.map(|r| r.unwrap().pkg.to_string()).collect();

        assert!(packages.contains(&"src".to_string()));
        assert!(
            !packages.contains(&"vendor".to_string()),
            "engine skip dir not pruned: {packages:?}"
        );
    }

    #[tokio::test]
    async fn get_and_list_skip_pruned_packages() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        let vendor_dep = root.join("vendor/dep");
        fs::create_dir_all(&vendor_dep).unwrap();
        fs::write(
            vendor_dep.join("BUILD"),
            r#"target(name = "t", driver = "d")"#,
        )
        .unwrap();

        // `vendor` is an engine skip dir; a target directly addressed under it
        // must not resolve, and listing it yields nothing.
        let provider = Provider::from_options(
            root.to_path_buf(),
            &[root.join("vendor")],
            &[],
            &Options::new(),
            test_runtime(),
        )
        .expect("provider");

        let ctoken = StdCancellationToken::new();
        let got = provider.get(get_req("vendor/dep", "t"), &ctoken).await;
        assert!(
            matches!(got, Err(NotFound)),
            "expected NotFound for skipped pkg"
        );

        let listed = provider
            .list(
                ListRequest {
                    request_id: "test".to_string(),
                    package: PkgBuf::from("vendor/dep"),
                    states: vec![],
                    executor: std::sync::Arc::new(hplugin::provider::NoopExecutor),
                },
                &ctoken,
            )
            .await
            .unwrap();
        assert_eq!(listed.count(), 0);
    }

    #[tokio::test]
    async fn test_list_packages() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        // Structure:
        // root/
        //   BUILD (root package "")
        //   a/
        //     b/
        //       BUILD
        //   c/
        //     BUILD

        fs::write(root.join("BUILD"), "").unwrap();
        let ab = root.join("a").join("b");
        fs::create_dir_all(&ab).unwrap();
        fs::write(ab.join("BUILD"), "").unwrap();

        let c = root.join("c");
        fs::create_dir_all(&c).unwrap();
        fs::write(c.join("BUILD"), "").unwrap();

        let provider = Provider {
            root: root.to_path_buf(),
            ..Provider::default()
        };

        let req = ListPackagesRequest {
            prefix: PkgBuf::from(""),
        };
        let ctoken = StdCancellationToken::new();
        let res = provider.list_packages(req, &ctoken).await.unwrap();
        let packages: Vec<String> = res.map(|r| r.unwrap().pkg.to_string()).collect();

        assert_eq!(packages.len(), 4);
        assert!(packages.contains(&"".to_string()));
        assert!(packages.contains(&"a/b".to_string()));
        assert!(packages.contains(&"a".to_string())); // parent of a/b
        assert!(packages.contains(&"c".to_string()));
    }

    /// Create a directory whose name is the raw byte sequence `raw`, or `None`
    /// when the filesystem refuses it. APFS rejects names that are not valid
    /// UTF-8 with `EILSEQ`, so this fixture cannot be built on
    /// `aarch64-apple-darwin`; callers skip loudly rather than assert on a
    /// package directory that was never created.
    fn try_create_non_utf8_package(root: &Path, raw: &[u8]) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let dir = root.join(std::ffi::OsStr::from_bytes(raw));
        match fs::create_dir(&dir) {
            Ok(()) => {
                fs::write(dir.join("BUILD"), "").unwrap();
                Some(dir)
            }
            Err(e) => {
                // Expected only on macOS. On Linux — the one target that
                // exercises the fix — a refusal means `$TMPDIR` cannot host the
                // fixture, and skipping would make the only real coverage a
                // silent green.
                assert!(
                    cfg!(target_os = "macos"),
                    "the non-UTF-8 package fixture must be constructible on this target, \
                     but {root:?} refused it: {e}"
                );
                eprintln!(
                    "SKIP: this filesystem refuses non-UTF-8 directory names ({e}); \
                     the non-UTF-8 package fixture cannot be built here"
                );
                None
            }
        }
    }

    /// A package directory heph cannot name must fail the walk. Dropping it
    /// silently removed the package — and every ancestor it would have inserted
    /// — from the sorted list that feeds the def hash, so adding or editing a
    /// BUILD file under it changed nothing anywhere.
    #[tokio::test]
    async fn list_packages_rejects_a_non_utf8_package_dir() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        fs::write(root.join("BUILD"), "").unwrap();
        let Some(_bad) = try_create_non_utf8_package(root, b"caf\xe9") else {
            return;
        };

        let provider = Provider {
            root: root.to_path_buf(),
            ..Provider::default()
        };
        let ctoken = StdCancellationToken::new();
        let err = provider
            .list_packages(
                ListPackagesRequest {
                    prefix: PkgBuf::from(""),
                },
                &ctoken,
            )
            .await
            .err()
            .expect("a package dir heph cannot name must fail, not disappear from the list");
        assert!(
            format!("{err:#}").contains("not valid UTF-8"),
            "error should say why, got: {err:#}"
        );
    }

    /// Two package directories whose names `to_string_lossy` would both render
    /// as `caf\u{FFFD}` — one package name for two distinct trees, hence one
    /// def hash for two distinct definitions. Neither fusing them nor dropping
    /// them is acceptable.
    #[tokio::test]
    async fn list_packages_rejects_package_dirs_that_would_fuse_under_lossy_rendering() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        fs::write(root.join("BUILD"), "").unwrap();
        let Some(_a) = try_create_non_utf8_package(root, b"caf\xe9") else {
            return;
        };
        let Some(_b) = try_create_non_utf8_package(root, b"caf\xe8") else {
            return;
        };

        let provider = Provider {
            root: root.to_path_buf(),
            ..Provider::default()
        };
        let ctoken = StdCancellationToken::new();
        let err = provider
            .list_packages(
                ListPackagesRequest {
                    prefix: PkgBuf::from(""),
                },
                &ctoken,
            )
            .await
            .err()
            .expect("two directories that render to one lossy name must not become one package");
        // The report has to distinguish them, or it names a directory the user
        // cannot tell from its neighbour — the very fusion being rejected.
        let msg = format!("{err:#}");
        assert!(
            msg.contains(r"\xE9") || msg.contains(r"\xE8"),
            "error must name the offending bytes escaped, got: {msg}"
        );
    }

    /// Package names are the directory bytes verbatim — heph applies no Unicode
    /// normalization, on any supported target. Pins the exemption documented on
    /// [`PackageList`]: a normalization pass here would fold the NFC and NFD
    /// spellings of a name into one package, and would re-key every target in a
    /// workspace with non-ASCII package names. Both filesystems in the supported
    /// set store the bytes they were given (APFS is normalization-preserving; it
    /// is only *lookup* that is insensitive), so this holds identically on
    /// Linux and macOS.
    #[tokio::test]
    async fn package_names_are_the_directory_bytes_not_a_normalized_form() {
        // "café" decomposed: `e` + U+0301 COMBINING ACUTE ACCENT.
        let nfd = "cafe\u{301}";
        let nfc = "caf\u{e9}";
        assert_ne!(nfd, nfc);

        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();
        fs::write(root.join("BUILD"), "").unwrap();
        let pkg = root.join(nfd);
        fs::create_dir(&pkg).unwrap();
        fs::write(pkg.join("BUILD"), "").unwrap();

        // `$TMPDIR` may sit on one of the mounts the exemption names as *not*
        // byte-preserving (HFS+, SMB, a container-VM share). Assert what heph
        // does with the bytes the filesystem kept, not what the filesystem did.
        let stored = fs::read_dir(root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| n != "BUILD");
        if stored.as_deref() != Some(nfd) {
            eprintln!(
                "SKIP: this filesystem did not preserve the decomposed name \
                 (stored {stored:?}); nothing to pin here"
            );
            return;
        }

        let provider = Provider {
            root: root.to_path_buf(),
            ..Provider::default()
        };
        let ctoken = StdCancellationToken::new();
        let res = provider
            .list_packages(
                ListPackagesRequest {
                    prefix: PkgBuf::from(""),
                },
                &ctoken,
            )
            .await
            .unwrap();
        let packages: Vec<String> = res.map(|r| r.unwrap().pkg.to_string()).collect();

        assert!(
            packages.iter().any(|p| p == nfd),
            "expected the decomposed name verbatim, got {packages:?}"
        );
        assert!(
            !packages.iter().any(|p| p == nfc),
            "package names must not be normalized, got {packages:?}"
        );
    }

    #[tokio::test]
    async fn test_list_packages_custom_pattern() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        // Structure:
        // root/
        //   BUILD.heph
        //   a/
        //     BUILD.heph

        fs::write(root.join("BUILD.heph"), "").unwrap();
        let a = root.join("a");
        fs::create_dir_all(&a).unwrap();
        fs::write(a.join("BUILD.heph"), "").unwrap();

        // Should NOT be found
        fs::write(root.join("BUILD"), "").unwrap();

        let provider = Provider {
            root: root.to_path_buf(),
            build_file_patterns: vec![glob::Pattern::new("BUILD.heph").unwrap()],
            ..Provider::default()
        };

        let req = ListPackagesRequest {
            prefix: PkgBuf::from(""),
        };
        let ctoken = StdCancellationToken::new();
        let res = provider.list_packages(req, &ctoken).await.unwrap();
        let packages: Vec<String> = res.map(|r| r.unwrap().pkg.to_string()).collect();

        assert_eq!(packages.len(), 2);
        assert!(packages.contains(&"".to_string()));
        assert!(packages.contains(&"a".to_string()));
    }

    #[tokio::test]
    async fn test_list_packages_multiple_patterns() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        // Structure:
        // root/
        //   BUILD
        //   a/
        //     BUILD.heph
        //   b/
        //     BUILD.other

        fs::write(root.join("BUILD"), "").unwrap();
        let a = root.join("a");
        fs::create_dir_all(&a).unwrap();
        fs::write(a.join("BUILD.heph"), "").unwrap();
        let b = root.join("b");
        fs::create_dir_all(&b).unwrap();
        fs::write(b.join("BUILD.other"), "").unwrap();

        let provider = Provider {
            root: root.to_path_buf(),
            build_file_patterns: vec![
                glob::Pattern::new("BUILD").unwrap(),
                glob::Pattern::new("BUILD.heph").unwrap(),
                glob::Pattern::new("BUILD.other").unwrap(),
            ],
            ..Provider::default()
        };

        let req = ListPackagesRequest {
            prefix: PkgBuf::from(""),
        };
        let ctoken = StdCancellationToken::new();
        let res = provider.list_packages(req, &ctoken).await.unwrap();
        let packages: Vec<String> = res.map(|r| r.unwrap().pkg.to_string()).collect();

        assert_eq!(packages.len(), 3);
        assert!(packages.contains(&"".to_string()));
        assert!(packages.contains(&"a".to_string()));
        assert!(packages.contains(&"b".to_string()));
    }

    #[tokio::test]
    async fn test_list_packages_glob_pattern() {
        let tmp_dir = tempdir().unwrap();
        let root = tmp_dir.path();

        // Structure:
        // root/
        //   foo.BUILD
        //   a/
        //     bar.BUILD
        //   b/
        //     notabuild.txt   (must NOT match)

        fs::write(root.join("foo.BUILD"), "").unwrap();
        let a = root.join("a");
        fs::create_dir_all(&a).unwrap();
        fs::write(a.join("bar.BUILD"), "").unwrap();
        let b = root.join("b");
        fs::create_dir_all(&b).unwrap();
        fs::write(b.join("notabuild.txt"), "").unwrap();

        let provider = Provider {
            root: root.to_path_buf(),
            build_file_patterns: vec![glob::Pattern::new("*.BUILD").unwrap()],
            ..Provider::default()
        };

        let req = ListPackagesRequest {
            prefix: PkgBuf::from(""),
        };
        let ctoken = StdCancellationToken::new();
        let res = provider.list_packages(req, &ctoken).await.unwrap();
        let packages: Vec<String> = res.map(|r| r.unwrap().pkg.to_string()).collect();

        assert_eq!(packages.len(), 2);
        assert!(packages.contains(&"".to_string()));
        assert!(packages.contains(&"a".to_string()));
        assert!(!packages.contains(&"b".to_string()));
    }

    #[tokio::test]
    async fn test_run_pkg_glob_pattern() {
        let tmp_dir = tempdir().unwrap();
        let pkg_name = "mypkg".to_string();
        let pkg_path = tmp_dir.path().join(&pkg_name);
        fs::create_dir_all(&pkg_path).unwrap();

        let build_content = r#"
target(
    name = "globtarget",
    driver = "mydriver",
)
"#;
        fs::write(pkg_path.join("my.BUILD"), build_content).unwrap();

        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            build_file_patterns: vec![glob::Pattern::new("*.BUILD").unwrap()],
            ..Provider::default()
        };

        let result = provider.run_pkg(&pkg_name).await.unwrap();
        assert_eq!(result.targets().len(), 1);
        assert_eq!(result.targets()[0].name, "globtarget");
    }

    #[tokio::test]
    async fn probe_returns_provider_states_from_build_file() {
        use hcore::htvalue::Value;

        let tmp_dir = tempdir().unwrap();
        let pkg_name = "p";
        let pkg_path = tmp_dir.path().join(pkg_name);
        fs::create_dir_all(&pkg_path).unwrap();

        let build_content = r#"
provider_state(provider = "go", root = "src", strict = True)
"#;
        fs::write(pkg_path.join("BUILD"), build_content).unwrap();

        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            ..Provider::default()
        };

        let ctoken = StdCancellationToken::new();
        let res = provider
            .probe(
                ProbeRequest {
                    request_id: "test".to_string(),
                    package: PkgBuf::from(pkg_name),
                },
                &ctoken,
            )
            .await
            .unwrap();

        assert_eq!(res.states.len(), 1);
        let s = &res.states[0];
        assert_eq!(s.package, PkgBuf::from(pkg_name));
        assert_eq!(s.provider, "go");
        assert_eq!(s.state.get("root"), Some(&Value::String("src".to_string())));
        assert_eq!(s.state.get("strict"), Some(&Value::Bool(true)));
        assert!(!s.state.contains_key("provider"));
    }

    #[tokio::test]
    async fn probe_missing_provider_kwarg_errors() {
        let tmp_dir = tempdir().unwrap();
        let pkg_name = "p";
        let pkg_path = tmp_dir.path().join(pkg_name);
        fs::create_dir_all(&pkg_path).unwrap();
        fs::write(pkg_path.join("BUILD"), "provider_state(root=\"x\")").unwrap();

        let provider = Provider {
            root: tmp_dir.path().to_path_buf(),
            ..Provider::default()
        };
        let ctoken = StdCancellationToken::new();
        let err = match provider
            .probe(
                ProbeRequest {
                    request_id: "test".to_string(),
                    package: PkgBuf::from(pkg_name),
                },
                &ctoken,
            )
            .await
        {
            Ok(_) => panic!("missing provider must error"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("missing provider"), "{msg}");
    }

    // ---- the check targets ------------------------------------------------

    const CHECKS: [&str; 3] = ["build-lint-check", "build-format-check", "build-format"];

    /// A workspace holding `files`, and a provider over it with the checks on
    /// (as `plugin_parts` builds it) or off (`Provider` alone).
    fn checks_ws(files: &[(&str, &str)], checks: bool) -> (tempfile::TempDir, Provider) {
        let tmp = tempdir().expect("tempdir");
        for (path, content) in files {
            let abs = tmp.path().join(path);
            fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
            fs::write(&abs, content).expect("write");
        }
        let provider = checks_provider(tmp.path(), checks);
        (tmp, provider)
    }

    /// A fresh provider over `root`, as the next `heph` invocation builds.
    fn checks_provider(root: &std::path::Path, checks: bool) -> Provider {
        let mut opts = Options::new();
        opts.insert(
            "defaultDriver".to_string(),
            serde_yaml::Value::String("exec".to_string()),
        );
        opts.insert(
            "skip".to_string(),
            serde_yaml::from_str("[skipped]").expect("yaml"),
        );
        let provider = Provider::from_options(root.to_path_buf(), &[], &[], &opts, test_runtime())
            .expect("provider");
        if checks {
            provider.with_checks(ChecksOptions::default())
        } else {
            provider
        }
    }

    async fn listed(provider: &Provider, pkg: &str) -> Vec<hplugin::provider::ListResponse> {
        provider
            .list(
                ListRequest {
                    request_id: "test".to_string(),
                    package: PkgBuf::from(pkg),
                    states: vec![],
                    executor: Arc::new(NoopExecutor),
                },
                &StdCancellationToken::new(),
            )
            .await
            .expect("list")
            .map(|r| r.expect("entry"))
            .collect()
    }

    fn names(listed: &[hplugin::provider::ListResponse]) -> Vec<String> {
        listed.iter().map(|r| r.addr.name.clone()).collect()
    }

    async fn get_check(
        provider: &Provider,
        pkg: &str,
        name: &str,
    ) -> Result<GetResponse, GetError> {
        provider
            .get(get_req(pkg, name), &StdCancellationToken::new())
            .await
    }

    #[tokio::test]
    async fn lists_check_targets() {
        let (_tmp, provider) = checks_ws(&[("pkg/BUILD", "target(name = \"t\")\n")], true);
        let listed = listed(&provider, "pkg").await;
        assert_eq!(names(&listed), ["t", CHECKS[0], CHECKS[1], CHECKS[2]]);
        let facts = |name: &str| {
            &listed
                .iter()
                .find(|r| r.addr.name == name)
                .expect("listed")
                .facts
        };
        for (name, labels, driver, codegen) in [
            (
                "build-lint-check",
                &["build-lint-check", "lint-check"][..],
                "buildfile.lint_check",
                false,
            ),
            (
                "build-format-check",
                &["build-format-check", "format-check"][..],
                "buildfile.format_check",
                false,
            ),
            (
                "build-format",
                &["build-format", "fix", "format"][..],
                "buildfile.format",
                true,
            ),
        ] {
            let f = facts(name);
            let labels: Vec<String> = labels.iter().map(|l| (*l).to_string()).collect();
            assert_eq!(f.labels(), Some(&labels[..]), "{name}");
            assert_eq!(f.driver(), Some(driver), "{name}");
            assert_eq!(f.has_codegen(), Some(codegen), "{name}");
        }
    }

    /// The provider's own walks share their parses: three checks in each of two
    /// packages that load one file parse the three files once each.
    #[tokio::test]
    async fn checks_of_all_packages_share_their_parses() {
        let build = "load(\"//lib/defs.star\", \"X\")\n";
        let (_tmp, mut provider) = checks_ws(
            &[
                ("a/BUILD", build),
                ("b/BUILD", build),
                ("lib/defs.star", "X = 1\n"),
            ],
            true,
        );
        provider.parsed_loads = Arc::new(ParsedLoads::settled());
        for pkg in ["a", "b"] {
            for check in CHECKS {
                get_check(&provider, pkg, check).await.expect("get");
            }
        }
        let parses = &provider.parsed_loads.parses;
        assert_eq!(parses.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    /// Every fact `list` reports for a check equals what `get` and the
    /// driver's `parse` give: the labels and driver from the spec, and
    /// `has_codegen` from whether the def has an `in_place` output.
    #[tokio::test]
    async fn check_listed_facts_equal_spec_and_def() {
        use hplugin::driver::targetdef::path::CodegenMode;
        let (_tmp, provider) = checks_ws(
            &[
                ("pkg/BUILD", "load(\"//lib/defs.star\", \"X\")\n"),
                ("lib/defs.star", "X = 1\n"),
            ],
            true,
        );
        for entry in listed(&provider, "pkg").await {
            let spec = get_check(&provider, "pkg", &entry.addr.name)
                .await
                .expect("get")
                .target_spec;
            let mut labels = spec.labels.clone();
            labels.sort();
            assert_eq!(entry.facts.labels(), Some(&labels[..]));
            assert_eq!(entry.facts.driver(), Some(spec.driver.as_str()));
            let spec_labels = spec.labels.clone();
            let def = crate::pluginbuildfile::checks::drivers::parse_spec(spec, "v1");
            assert_eq!(def.labels, spec_labels);
            let codegen = def
                .outputs
                .iter()
                .flat_map(|o| &o.paths)
                .any(|p| p.codegen_tree != CodegenMode::None);
            assert_eq!(
                entry.facts.has_codegen(),
                Some(codegen),
                "{}",
                entry.addr.name
            );
        }
    }

    #[tokio::test]
    async fn lists_check_targets_without_targets() {
        let (_tmp, provider) = checks_ws(
            &[
                ("empty/BUILD", "# nothing\n"),
                ("helper/defs.BUILD", "X = 1\n"),
            ],
            true,
        );
        assert_eq!(names(&listed(&provider, "empty").await), CHECKS);
        assert_eq!(names(&listed(&provider, "helper").await), CHECKS);
        for name in CHECKS {
            get_check(&provider, "helper", name)
                .await
                .expect("resolves");
        }
    }

    #[tokio::test]
    async fn check_targets_not_found() {
        let (_tmp, provider) = checks_ws(
            &[
                ("pkg/BUILD", "X = 1\n"),
                ("nobuild/defs.star", "X = 1\n"),
                ("skipped/BUILD", "X = 1\n"),
            ],
            true,
        );
        for (pkg, name) in [
            ("nobuild", "build-lint-check"),
            ("missing", "build-format"),
            ("pkg", "build-lint-checkx"),
            ("pkg", "build-lint"),
            ("skipped", "build-format-check"),
        ] {
            assert!(
                matches!(get_check(&provider, pkg, name).await, Err(NotFound)),
                "//{pkg}:{name}"
            );
        }
        assert!(listed(&provider, "nobuild").await.is_empty());
        assert!(listed(&provider, "skipped").await.is_empty());
        // A check addr with args is not a check.
        let mut req = get_req("pkg", "build-format");
        req.addr = Addr::new(
            PkgBuf::from("pkg"),
            "build-format".to_string(),
            std::collections::BTreeMap::from([("x".to_string(), "1".to_string())]),
        );
        assert!(matches!(
            provider.get(req, &StdCancellationToken::new()).await,
            Err(NotFound)
        ));
    }

    /// A directory without a BUILD file of its own gets no checks, though a
    /// child holds one and the walk lists it as a package; nor does a
    /// package that escapes the workspace, though the dir it names has one.
    #[tokio::test]
    async fn no_build_file_dir_gets_no_checks() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path().join("ws");
        for (path, content) in [
            ("ws/parent/child/BUILD", "X = 1\n"),
            ("outside/BUILD", "X = 1\n"),
        ] {
            let abs = tmp.path().join(path);
            fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
            fs::write(&abs, content).expect("write");
        }
        let provider = checks_provider(&root, true);
        for pkg in ["parent", "../outside"] {
            let res = provider.run_pkg(pkg).await.expect("evaluates");
            assert!(!res.has_build_file, "{pkg}");
            assert!(listed(&provider, pkg).await.is_empty(), "{pkg}");
            for name in CHECKS {
                assert!(
                    matches!(get_check(&provider, pkg, name).await, Err(NotFound)),
                    "//{pkg}:{name}"
                );
            }
        }
        assert!(
            provider
                .run_pkg("parent/child")
                .await
                .expect("evaluates")
                .has_build_file
        );
        assert_eq!(names(&listed(&provider, "parent/child").await), CHECKS);
    }

    #[tokio::test]
    async fn bare_provider_lists_no_checks() {
        let (_tmp, provider) = checks_ws(&[("pkg/BUILD", "target(name = \"t\")\n")], false);
        assert_eq!(names(&listed(&provider, "pkg").await), ["t"]);
        for name in CHECKS {
            assert!(matches!(
                get_check(&provider, "pkg", name).await,
                Err(NotFound)
            ));
        }
    }

    #[tokio::test]
    async fn eval_error_not_not_found() {
        let (_tmp, provider) = checks_ws(&[("pkg/BUILD", "fail(\"broken here\")\n")], true);
        for name in CHECKS {
            match get_check(&provider, "pkg", name).await {
                Err(GetError::Other(e)) => {
                    let msg = format!("{e:#}");
                    assert!(msg.contains("broken here"), "{name}: {msg}");
                }
                Err(NotFound) => panic!("{name}: NotFound"),
                Ok(_) => panic!("{name}: resolved"),
            }
        }
    }

    #[tokio::test]
    async fn user_target_shadows_check() {
        let (_tmp, provider) = checks_ws(
            &[(
                "pkg/BUILD",
                "target(name = \"build-format\", driver = \"mine\")\n",
            )],
            true,
        );
        let listed = listed(&provider, "pkg").await;
        assert_eq!(
            names(&listed),
            ["build-format", "build-lint-check", "build-format-check"]
        );
        let spec = get_check(&provider, "pkg", "build-format")
            .await
            .expect("get")
            .target_spec;
        assert_eq!(spec.driver, "mine");
        assert_eq!(
            crate::pluginbuildfile::checks::targets::shadowed(["build-format", "t"])
                .into_iter()
                .collect::<Vec<_>>(),
            ["build-format"]
        );
    }

    /// The shadow record follows the BUILD file: once the conflict is fixed,
    /// listing the package again clears what was recorded for it. `run_pkg`
    /// is memoized per provider, so the second list is a fresh provider (the
    /// next `heph` invocation) writing to the same record.
    #[tokio::test]
    async fn shadow_record_cleared_when_fixed() {
        let shadowed = ShadowedChecks::default();
        let (tmp, provider) = checks_ws(
            &[(
                "pkg/BUILD",
                "target(name = \"build-format\", driver = \"mine\")\n",
            )],
            true,
        );
        let provider = provider.with_shadowed_checks(shadowed.clone());
        listed(&provider, "pkg").await;
        let found: Vec<String> = shadowed.all().iter().map(|s| s.addr.format()).collect();
        assert_eq!(found, ["//pkg:build-format"]);

        fs::write(
            tmp.path().join("pkg/BUILD"),
            "target(name = \"fmt\", driver = \"mine\")\n",
        )
        .expect("fix the BUILD file");
        let provider = checks_provider(tmp.path(), true).with_shadowed_checks(shadowed.clone());
        listed(&provider, "pkg").await;
        assert!(shadowed.all().is_empty(), "{:?}", shadowed.all());
    }

    #[test]
    fn option_decodes() {
        let decode = |yaml: &str| {
            let opts: Options = serde_yaml::from_str(yaml).expect("yaml");
            ChecksOptions::from_options(&opts)
        };
        assert_eq!(decode("{}").expect("ok"), ChecksOptions::default());
        assert!(!ChecksOptions::default().require_type_annotations);
        assert!(
            decode("{requireTypeAnnotations: true}")
                .expect("ok")
                .require_type_annotations
        );
        assert_eq!(decode("{indent: 2}").expect("ok").indent, 2);
        let err = decode("{requireTypeAnnotations: \"yes\"}").expect_err("a string is refused");
        assert!(
            format!("{err:#}").contains("requireTypeAnnotations"),
            "{err:#}"
        );
        // The provider accepts the key.
        let dir = tempdir().expect("tempdir");
        let opts: Options = serde_yaml::from_str("{requireTypeAnnotations: true}").expect("yaml");
        Provider::from_options(dir.path().to_path_buf(), &[], &[], &opts, test_runtime())
            .expect("accepted");
    }
}
