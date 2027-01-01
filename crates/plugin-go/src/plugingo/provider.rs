use crate::plugingo::addr_util::{
    GoPackageKind, GoPkgResolver, encode_firstparty, encode_stdlib, encode_thirdparty,
    encode_thirdparty_download,
};
use crate::plugingo::cc_toolchain;
use crate::plugingo::delve;
use crate::plugingo::driver_link;
use crate::plugingo::driver_lint::LintVariant;
use crate::plugingo::driver_lint_inspect::LINT_INSPECT_TARGET;
use crate::plugingo::errors::NoGoFilesError;
use crate::plugingo::factors::{self, Factors, VariantRef, current_goarch, current_goos};
use crate::plugingo::gocache;
use crate::plugingo::govet;
use crate::plugingo::host_toolchain;
use crate::plugingo::lint_staging;
use crate::plugingo::listed;
use crate::plugingo::pkg_analysis::{
    GoPackage, PackageAddrs, decode_go_package, decode_package_addrs, find_module_for_import,
    is_stdlib_import_path, parse_go_mod_go_version, parse_go_mod_module_path,
    parse_go_mod_requires, parse_go_mod_toolchain, parse_go_sum_modules, path_in_prefix,
};
use crate::plugingo::target_attached::{self, TestBinary, UseCase};
use crate::plugingo::target_bin;
use crate::plugingo::target_golist;
use crate::plugingo::target_lib;
use crate::plugingo::target_modfiles;
use crate::plugingo::target_std;
use crate::plugingo::target_test;
use crate::plugingo::test_gen::{self, TEST_GEN, XTEST_BINARY_TARGET, as_written};
use crate::plugingo::thirdparty;
use crate::plugingo::toolchain;
use crate::plugingo::toolchain_probe;
use crate::plugingo::variant;
use anyhow::Context;
use async_trait::async_trait;
use enclose::enclose;
use futures::StreamExt as _;
use futures::future::{BoxFuture, try_join_all};
use futures::stream::FuturesUnordered;
use hbuiltins::pluginfs;
use hcore::hasync::Cancellable;
use hcore::hmemoizer::{Memoizer, downcast_chain_ref, unwrap_arc_err};
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hcore::htvalue::{Value, parse_strings};
use hmodel::htaddr::Addr;
use hmodel::htpkg::{PkgBuf, join_rel_checked_pkg};
use hplugin::driver::Deferred;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::htspec::{FromSpecValue, KeyedType, SpecStruct, UnknownOptions};
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ListedFacts, Provider as ProviderTrait,
    ProviderExecutor, State,
};
use hwalk::{CachedWalker, EntryKind, Ignore};
use parking_lot::RwLock;
use plugin_sdk::WalkIgnore;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

pub struct Config {
    /// Toolchain spec every build/test/list target resolves against. Either a
    /// pinned version (hermetic SDK at `//@heph/go/toolchain/<go_version>:go`)
    /// or [`toolchain::HOST`] (use the host `go`). Set via the required `gotool`
    /// provider option; programmatic callers (tests) set it here directly.
    pub go_version: String,
    /// Expected SHA-256 of each hermetic SDK tarball, keyed by
    /// [`toolchain::checksum_key`] (`"<version>/<goos>/<goarch>"`). Populated
    /// from the optional `checksums` provider option. The SDK of a host triple
    /// that has no entry is downloaded without verification, and the toolchain
    /// driver warns. Empty for `gotool = "host"`.
    pub sdk_checksums: HashMap<String, String>,
    /// Addr of the `heph-govet` binary the lint/format targets exec. Defaults to
    /// [`govet::default_addr`], the one in this plugin's own package. Point it at
    /// a build target (e.g. `//tools/heph-govet:build`, inside heph's own repo) to
    /// use a from-source binary instead. Set via the optional `govet` provider
    /// option.
    ///
    /// An addr that carries args is used as it is. Otherwise the host's go
    /// factors (`goos`/`goarch`) are added, since the tool always runs natively
    /// (see [`ProviderInner::govet_tool_addr`]).
    pub govet: String,
    /// C toolchain spec, the `cc` counterpart to [`Config::go_version`]'s
    /// `gotool`: the addr of a target producing a C compiler. Used only where a
    /// **race** build needs cgo. That is linux, where Go's `runtime/race` is a
    /// cgo package (see [`factors::cgo_required`]).
    ///
    /// Set via the optional `cctool` provider option. Defaults to
    /// [`cc_toolchain::default_addr`], the host `cc` exposed by the hostbin
    /// provider, as `gotool = "//@heph/bin:go"` does for Go. Point it at another
    /// target (e.g. a gcc built by nix) to stop depending on the host's. It is
    /// staged as a tool, and its output file named `cc` is the compiler.
    ///
    /// Only a race target on linux references it, so no other build resolves it.
    pub cctool: String,
    /// Exec runner every generated Go target runs its tooling under: the
    /// plugin's `runner:` option. The `go_*` drivers take it as their default.
    /// The other generated targets (the bash std install, the thirdparty
    /// download) have a driver without that default, and get it as their
    /// `runner` field.
    ///
    /// Both are needed. If only the compile drivers used the runner, a
    /// `gotool = "host"` build would compile packages with the environment's Go
    /// against a standard library that the *host's* Go built. The linker rejects
    /// that: `could not import fmt (object is [... go1.26.2 ...] expected [...
    /// go1.26.5 ...])`.
    pub runner: Option<String>,
    /// The target whose single output is the `dlv` executable the debug
    /// families (`test_debug`, `xtest_debug`) run their test binary under: the
    /// plugin's `dlv` option. heph ships no delve. `None` leaves the families
    /// listed and resolvable, and running one fails saying how to set it (see
    /// [`delve`]). Checked to be an absolute address when the provider is
    /// built.
    pub dlv: Option<String>,
    /// Directories pruned during package discovery: engine skip dirs/globs plus
    /// this provider's own `skip` option. See [`hwalk::Ignore`]. What an
    /// importer needs of a package in one ([`IMPORTED_TARGET_NAMES`]) resolves
    /// all the same. Set by [`Config::with_skip`].
    pub skip: Arc<Ignore>,
    /// This provider's own `skip` option alone: nothing resolves in these.
    pub own_skip: Arc<Ignore>,
    /// What the names of heph's own directories start with, as heph says. Set
    /// by [`Config::with_skip`].
    pub heph_prefixes: Vec<String>,
    /// Reject target names this provider doesn't own *before* the `_golist`
    /// resolve (see [`is_known_go_target_name`]). On by default: it avoids a
    /// wasted `go list` for foreign names (e.g. a buildfile codegen target
    /// sharing a Go package dir) and the cycle that resolve would cause.
    ///
    /// Results are correct without it: the engine handles that cycle itself, by
    /// going on to the next provider. Tests of that engine path turn it off.
    pub foreign_name_guard: bool,
    /// Shared cross-run filesystem-walk cache. `collect_go_packages` reads each
    /// directory through it, so an unchanged tree skips `readdir` (package
    /// identity depends only on the directory layout, which the walker caches by
    /// mtime). Disabled by default, so a unit test that builds a bare provider
    /// reads the disk. The engine gives the shared walker via `from_options`.
    pub walker: Arc<CachedWalker>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            go_version: toolchain::DEFAULT_GO_VERSION.to_string(),
            sdk_checksums: HashMap::new(),
            govet: govet::default_addr(),
            cctool: cc_toolchain::default_addr(),
            runner: None,
            dlv: None,
            skip: Arc::new(Ignore::nothing()),
            own_skip: Arc::new(Ignore::nothing()),
            heph_prefixes: Vec::new(),
            foreign_name_guard: true,
            walker: Arc::new(CachedWalker::disabled()),
        }
    }
}

impl Config {
    /// Skips what no walk of the workspace enters (`walks`, from heph) and what
    /// the provider's own `skip` option names (`own`). Nothing resolves in a
    /// directory that heph names by its prefix either: those are heph's.
    pub fn with_skip(mut self, walks: &WalkIgnore, own: &[String]) -> anyhow::Result<Self> {
        let prefixes = &walks.dir_prefixes;
        self.heph_prefixes.clone_from(prefixes);
        self.own_skip = Arc::new(Ignore::with_dir_prefixes(&[], prefixes, own)?);
        self.skip = if walks.dirs.is_empty() && walks.globs.is_empty() {
            Arc::clone(&self.own_skip)
        } else {
            let globs = [walks.globs.as_slice(), own].concat();
            Arc::new(Ignore::with_dir_prefixes(&walks.dirs, prefixes, &globs)?)
        };
        Ok(self)
    }
}

/// The public type. It wraps `Arc<ProviderInner>` so the futures of the trait
/// methods can own what they use instead of borrowing `&self`.
pub struct Provider {
    inner: Arc<ProviderInner>,
}

pub(crate) struct ProviderInner {
    workspace_root: PathBuf,
    /// heph package → Go package decoding and `go.mod` lookups, memoized for
    /// this provider's `workspace_root`. An `Arc` because the package walk
    /// carries it into a blocking task.
    pkgs: Arc<GoPkgResolver>,
    /// Go release the hermetic toolchain is pinned to (see [`Config::go_version`]).
    go_version: String,
    /// Expected SDK tarball checksums by [`toolchain::checksum_key`] (see
    /// [`Config::sdk_checksums`]).
    sdk_checksums: HashMap<String, String>,
    /// Addr of the `heph-govet` binary lint/format exec (see [`Config::govet`]).
    govet: String,
    /// Addr of the C compiler a cgo-needing race build stages (see
    /// [`Config::cctool`]).
    cctool: String,
    /// See [`Config::runner`].
    runner: Option<String>,
    /// See [`Config::dlv`].
    dlv: Option<String>,
    /// See [`Config::skip`].
    skip: Arc<Ignore>,
    /// See [`Config::own_skip`].
    own_skip: Arc<Ignore>,
    /// See [`Config::heph_prefixes`].
    heph_prefixes: Vec<String>,
    /// Shared cross-run fs-walk cache backing the package walk. See [`Config::walker`].
    walker: Arc<CachedWalker>,
    /// See [`Config::foreign_name_guard`].
    foreign_name_guard: bool,
    /// Where [`Memos`] work. `None`: on the runtime of the call that makes them.
    runtime: Option<tokio::runtime::Handle>,
    /// See [`ProviderInner::memos`].
    memos: OnceLock<Memos>,
    /// Cache: what `collect_direct_libs` / `collect_transitive_libs` returned,
    /// for the next `get` that asks for the same imports in the same variant.
    ///
    /// Holds finished answers only, never work in progress: each `get` makes
    /// its own executor calls, for the reason given on [`Memos::pkg`]. Two `get`s
    /// that need the same answer at once both work it out (the engine runs
    /// each `_golist` once), and never wait for each other. A failure is not
    /// kept either: a cycle one caller met says nothing about the next one.
    libs_cache: RwLock<HashMap<LibsKey, Arc<TransitiveDeps>>>,
    /// Cache: what each import path links and imports, per variant and module.
    /// Filled by every transitive walk ([`ProviderInner::import_closure`]) as
    /// it lists each package, so `fmt` is listed once for the 200 targets that
    /// reach it. Same rules as `libs_cache`.
    listed_packages: RwLock<HashMap<ClosureScope, Arc<Packages>>>,
    /// Cache: parsed `go.mod` per `module_root`. `resolve_libs` runs once per
    /// `LibsKey` (at least K×N times, for K target variants and N root packages
    /// in the module). Without the cache a build would read and parse the same
    /// `go.mod` hundreds of times. It needs no `Memoizer`: two callers may parse
    /// the same file at once, because parsing takes microseconds and always
    /// gives the same answer.
    go_mod_cache: RwLock<HashMap<PathBuf, Arc<GoModData>>>,
}

/// The caches whose work runs as tasks of a tokio runtime.
struct Memos {
    /// Cache: golist addr → parsed GoPackage. It holds the parse of the artifact
    /// only. `executor.result(golist_addr)` is always called outside the `once`
    /// closure, so every caller, owner or waiter, registers the
    /// `parent → golist_addr` edge in the engine's `DepDag`. If the executor
    /// call were cached here, a waiter would not register its dep, and a cycle
    /// between targets would become a deadlock in the memoizer.
    pkg: Memoizer<Addr, Result<Arc<GoPackage>, Arc<anyhow::Error>>>,
    /// Cache: golist addr → driver-resolved per-file addresses. Like `pkg`, it
    /// caches the parse, not the executor call.
    pkg_addrs: Memoizer<Addr, Result<Arc<PackageAddrs>, Arc<anyhow::Error>>>,
    /// Cache: what each module's golangci config makes its analyze targets
    /// stage, one read per request and file version (see `lint_staging`).
    lint_staging: lint_staging::StagingCache,
}

#[derive(Debug)]
pub(crate) struct GoModData {
    pub requires: Vec<(String, String)>,
    pub module_path: String,
    /// The `go` directive, the module's language version.
    pub go_version: Option<String>,
    /// The `toolchain` directive's name as written (`go1.22.5`).
    pub toolchain: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LibsKey {
    imports: Vec<String>,
    extra: Vec<String>,
    vref: VariantRef,
    module_root: PathBuf,
    transitive: bool,
}

/// What decides, beside the import path itself, what an import path reaches.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ClosureScope {
    vref: VariantRef,
    module_root: PathBuf,
}

/// The packages the walks of one [`ClosureScope`] have reached, and what the
/// `_golist` of each says once some walk has read it.
///
/// Only facts are kept: a listing that was read, never one being read. A walk
/// that needs a listing nobody has read yet asks the engine for it, whoever
/// else is asking, so no `get` ever waits here for another one.
#[derive(Default)]
struct Packages(RwLock<PackageTable>);

#[derive(Default)]
struct PackageTable {
    ids: HashMap<Arc<str>, PackageId>,
    /// By [`PackageId`].
    packages: Vec<Package>,
}

/// A package's place in [`PackageTable::packages`]: what a listing names its
/// imports by, and what a walk keeps its marks by, so that going over an
/// import hashes no path.
type PackageId = usize;

struct Package {
    path: Arc<str>,
    /// What its `_golist` says, set by the first walk to read it.
    listing: OnceLock<Listing>,
    /// How many walks are asking the engine for its listing right now. Only a
    /// hint of what another walk should ask for *last*: nothing waits on it.
    asking: Arc<AtomicUsize>,
}

/// What a walk that reaches a package finds there.
enum Known<'a> {
    Listed(&'a Listing),
    /// Not listed, and some walk is asking for the listing.
    Asked,
    Nothing,
}

impl Package {
    fn known(&self) -> Known<'_> {
        // `asking` first: when the last walk to ask has just stopped, this
        // sees the listing it set.
        let asked = self.asking.load(Ordering::Acquire) > 0;
        match self.listing.get() {
            Some(listing) => Known::Listed(listing),
            None if asked => Known::Asked,
            None => Known::Nothing,
        }
    }
}

/// One walk asking for a package's listing, until dropped: when the listing
/// is read, fails, or the walk is cancelled.
struct Asking(Arc<AtomicUsize>);

impl Asking {
    fn new(package: &Package) -> Self {
        package.asking.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(&package.asking))
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// One walk ([`ProviderInner::import_closure`]): who asks, and in what scope.
struct Walk<'a> {
    provider: &'a ProviderInner,
    executor: &'a Arc<dyn ProviderExecutor>,
    packages: &'a Packages,
    vref: &'a VariantRef,
    module_root: &'a Path,
    go_mod: &'a GoModData,
}

impl<'a> Walk<'a> {
    /// Ask the engine for the listing of `package`, and keep it there. The
    /// package counts as asked for from this call on, until the future is done
    /// or dropped.
    fn list<'w>(
        &'w self,
        id: PackageId,
        package: &Package,
    ) -> impl Future<Output = anyhow::Result<PackageId>> + use<'w, 'a> {
        let (path, asking) = (Arc::clone(&package.path), Asking::new(package));
        async move {
            let _asking = asking;
            let (_, lib, imports) = self
                .provider
                .resolve_import(
                    Arc::clone(self.executor),
                    &path,
                    self.vref,
                    &self.go_mod.requires,
                    &self.go_mod.module_path,
                    self.module_root,
                    // The walk goes on from the sub-imports: this is the one
                    // caller that needs them.
                    true,
                )
                .await?;
            let imports = self.packages.ids(
                imports
                    .iter()
                    .map(String::as_str)
                    .filter(|i| *i != "unsafe" && *i != "C"),
            );
            // The first walk to read it sets it. Another one read the same.
            if let Some(package) = self.packages.0.read().packages.get(id) {
                package.listing.get_or_init(|| Listing { lib, imports });
            }
            Ok(id)
        }
    }
}

/// What one package's `_golist` says about it.
#[derive(Debug)]
struct Listing {
    /// Its `build_lib`, if there is a lib to link.
    lib: Option<Addr>,
    /// What it imports, in the order its `_golist` lists them.
    imports: Vec<PackageId>,
}

impl Packages {
    /// The ids of `paths`, in their order, new ones for those not reached yet.
    fn ids<'a>(&self, paths: impl Iterator<Item = &'a str> + Clone) -> Vec<PackageId> {
        {
            let table = self.0.read();
            let known: Option<Vec<PackageId>> =
                paths.clone().map(|p| table.ids.get(p).copied()).collect();
            if let Some(known) = known {
                return known;
            }
        }
        let mut table = self.0.write();
        paths.map(|path| table.id(path)).collect()
    }
}

impl PackageTable {
    fn id(&mut self, path: &str) -> PackageId {
        if let Some(id) = self.ids.get(path) {
            return *id;
        }
        let id = self.packages.len();
        let path: Arc<str> = Arc::from(path);
        self.ids.insert(Arc::clone(&path), id);
        self.packages.push(Package {
            path,
            listing: OnceLock::new(),
            asking: Arc::default(),
        });
        id
    }

    /// The libs `roots` reach, deps first and each once: what linking them
    /// needs, in the order the importcfg lists it. A package comes after all
    /// it imports, those in the order its `_golist` names them, and where the
    /// first root to reach it puts it.
    ///
    /// Every package reached must be listed. Packages that import each other
    /// are an error: Go refuses them.
    fn libs(&self, roots: &[PackageId]) -> anyhow::Result<Vec<(String, Addr)>> {
        const OPEN: u8 = 1;
        const DONE: u8 = 2;
        let mut state = vec![0u8; self.packages.len()];
        let mut libs = Vec::new();
        // The packages being gone through, each with its imports left to see.
        let mut open: Vec<(
            PackageId,
            &Package,
            &Listing,
            std::slice::Iter<'_, PackageId>,
        )> = Vec::new();
        for root in roots {
            let mut next = Some(*root);
            loop {
                if let Some(id) = next.take() {
                    let (Some(seen), Some(package)) = (state.get_mut(id), self.packages.get(id))
                    else {
                        anyhow::bail!("no package {id}");
                    };
                    if *seen == OPEN {
                        let cycle: Vec<&str> = open
                            .iter()
                            .skip_while(|(at, ..)| *at != id)
                            .map(|(_, p, ..)| &*p.path)
                            .chain([&*package.path])
                            .collect();
                        anyhow::bail!("import cycle not allowed: {}", cycle.join(" -> "));
                    }
                    if *seen != DONE {
                        *seen = OPEN;
                        let listing = package
                            .listing
                            .get()
                            .with_context(|| format!("{} was not listed", package.path))?;
                        open.push((id, package, listing, listing.imports.iter()));
                    }
                }
                let Some((id, package, listing, imports)) = open.last_mut() else {
                    break;
                };
                if let Some(import) = imports.next() {
                    next = Some(*import);
                    continue;
                }
                if let Some(lib) = &listing.lib {
                    libs.push((package.path.to_string(), lib.clone()));
                }
                if let Some(seen) = state.get_mut(*id) {
                    *seen = DONE;
                }
                open.pop();
            }
        }
        Ok(libs)
    }
}

/// Read `file` out of a `_golist` target's output artifact, decoded by `decode`
/// and memoized in `cache` for the provider's lifetime.
///
/// `executor.result(golist_addr)` is called OUTSIDE the `once` closure, so
/// every caller, owner or waiter, goes through `Engine::result_addr`. That
/// registers the `parent → golist_addr` edge in the request's `DepDag`. If the
/// closure made the executor call, a waiter would not register its dep, and a
/// cycle between targets would become a deadlock in the memoizer. The cache
/// holds only the parse of the artifact, which is the expensive part.
///
/// Fast path: once the file is parsed here, a caller only needs to register
/// the `parent → golist_addr` dep edge (the host's cycle check). `note_dep`
/// does only that. A full `result()` would run the engine's whole result
/// pipeline and a lease round-trip again for every edge. A package's own
/// targets and its direct importers take this path. A transitive walk makes no
/// call at all for a package some walk has listed: it reads [`Packages`].
async fn read_golist_cached<T, D>(
    cache: &Memoizer<Addr, Result<Arc<T>, Arc<anyhow::Error>>>,
    executor: Arc<dyn ProviderExecutor>,
    golist_addr: &Addr,
    file: &'static str,
    decode: D,
) -> anyhow::Result<Arc<T>>
where
    T: Send + Sync + 'static,
    D: FnOnce(Box<dyn std::io::Read>) -> anyhow::Result<T> + Send + 'static,
{
    if let Some(cached) = cache.peek(golist_addr) {
        executor.note_dep(golist_addr).await?;
        return cached.map_err(unwrap_arc_err);
    }
    let result = executor.result(golist_addr).await?;
    cache
        .once(golist_addr.clone(), move || async move {
            let value = hcore::blocking::run(move || -> anyhow::Result<_> {
                for artifact in &result.artifacts {
                    for entry_result in artifact.walk()? {
                        let entry = entry_result?;
                        if entry.path.file_name().and_then(|n| n.to_str()) != Some(file) {
                            continue;
                        }
                        let data = match entry.kind {
                            hcore::hartifactcontent::WalkEntryKind::File { data, .. } => data,
                            hcore::hartifactcontent::WalkEntryKind::Symlink { .. } => continue,
                        };
                        return decode(data);
                    }
                }
                anyhow::bail!("_golist produced no {file}")
            })
            .await?;
            Ok(Arc::new(value))
        })
        .await
        .map_err(unwrap_arc_err)
}

impl Provider {
    pub fn new(workspace_root: PathBuf, runtime: tokio::runtime::Handle) -> anyhow::Result<Self> {
        Self::with_config(workspace_root, Config::default(), runtime)
    }

    /// The provider of a plugin, whose tasks run in the runtime of the first
    /// call ([`with_config`](Self::with_config) without one).
    pub fn from_options(
        workspace_root: PathBuf,
        walks: &WalkIgnore,
        opts: &hplugin::config::Options,
        walker: Arc<CachedWalker>,
    ) -> anyhow::Result<Self> {
        // `gotool` selects the Go toolchain and is REQUIRED: there is no
        // implicit default. Set it to one of:
        //   - `"host"`: use the host `go` (read from PATH / `go env GOROOT`
        //     inside the sandbox; not hermetic, see [`toolchain::HOST`]).
        //   - a pinned version like `"1.27.0"`: download that SDK and manage it
        //     hermetically (`//@heph/go/toolchain/<version>:go`).
        //   - a target address like `"//@heph/bin:go"` (host `go` via the hostbin
        //     provider) or `"//some/pkg:go"` (e.g. a nix-built `go`): use the
        //     `go` that target produces (see [`toolchain::is_target_ref`]).
        // `walk_db` configures the walker db of the cdylib, not this provider.
        // It is listed because the cdylib passes all its options here, and the
        // error for a mistyped key prints this list as the keys the plugin
        // accepts.
        hplugin::config::deny_unknown(
            "go provider",
            opts,
            &[
                "gotool",
                "govet",
                "cctool",
                "skip",
                "checksums",
                "runner",
                "walk_db",
                delve::DLV_OPTION,
            ],
        )?;
        let go_version: String = hplugin::config::decode_opt(opts, "go provider", "gotool")?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "go provider: `gotool` is required — set it to \"host\" (use the host go), \
                     a pinned version like \"{}\" (hermetic SDK download), or a target address \
                     like \"//@heph/bin:go\" (a target that produces the go toolchain)",
                    toolchain::DEFAULT_GO_VERSION
                )
            })?;
        // Optional: SDK tarball checksums keyed `"<version>/<goos>/<goarch>"`
        // (see `toolchain::checksum_key`). Only a pinned `gotool` uses them,
        // when its toolchain target is built.
        let sdk_checksums: HashMap<String, String> =
            hplugin::config::decode_opt(opts, "go provider", "checksums")?.unwrap_or_default();
        // Optional: the addr of the `heph-govet` binary lint/format exec. Unset,
        // it is the plugin's own (see [`govet`]).
        let govet = govet::read_option(opts)?;
        // The environment the Go toolchain runs in. The drivers read it too, but
        // some Go targets are bash targets (std install, the thirdparty
        // download) and take it as a spec field instead.
        let runner: Option<String> =
            hplugin::config::decode_opt::<String>(opts, "go provider", "runner")?
                .filter(|r| !r.is_empty());
        // Optional: the tool whose outputs hold the `cc` a race build stages
        // where race needs cgo (linux only; see `factors::cgo_required`). Unset,
        // it is the host `cc` via the hostbin provider. Only a race target
        // resolves it.
        let cctool: String = hplugin::config::decode_opt(opts, "go provider", "cctool")?
            .unwrap_or_else(cc_toolchain::default_addr);
        // Optional: the target producing the `dlv` the debug families run.
        // Unset, they still resolve; running one says how to set it.
        let dlv = delve::read_dlv_option(opts)?;
        let own_skip: Vec<String> =
            hplugin::config::decode_opt(opts, "go provider", "skip")?.unwrap_or_default();
        let config = Config {
            go_version,
            sdk_checksums,
            govet,
            cctool,
            runner,
            dlv,
            walker,
            ..Default::default()
        }
        .with_skip(walks, &own_skip)?;
        Self::with_config(workspace_root, config, None)
    }

    /// `runtime` is where the provider's own tasks run. `None` is for a plugin
    /// that is built before it has a runtime and is then called in one: it
    /// takes the first call's.
    pub fn with_config(
        workspace_root: PathBuf,
        config: Config,
        runtime: impl Into<Option<tokio::runtime::Handle>>,
    ) -> anyhow::Result<Self> {
        let dlv = config
            .dlv
            .as_deref()
            .map(delve::check_dlv_addr)
            .transpose()?;
        Ok(Self {
            inner: Arc::new(ProviderInner {
                pkgs: Arc::new(GoPkgResolver::new(workspace_root.clone())),
                workspace_root,
                go_version: config.go_version,
                sdk_checksums: config.sdk_checksums,
                govet: config.govet,
                cctool: config.cctool,
                runner: config.runner,
                dlv,
                skip: config.skip,
                own_skip: config.own_skip,
                heph_prefixes: config.heph_prefixes,
                walker: config.walker,
                foreign_name_guard: config.foreign_name_guard,
                runtime: runtime.into(),
                memos: OnceLock::new(),
                libs_cache: RwLock::new(HashMap::new()),
                listed_packages: RwLock::new(HashMap::new()),
                go_mod_cache: RwLock::new(HashMap::new()),
            }),
        })
    }
}

/// Recursively enumerate directories at or below `dir` that live under a
/// `go.mod` ancestor. Any dir under a Go module is a candidate package, whether
/// or not it has `.go` files. `_golist` decides what is real when the engine
/// queries it.
///
/// `under_gomod` is true once the walk has found a `go.mod` at or above `dir`.
/// Every descendant inherits it and skips the `find_go_mod` lookup. While it is
/// false, the cache of `find_go_mod` keeps the lookups cheap.
fn collect_go_packages(
    walker: &CachedWalker,
    dir: &Path,
    pkgs: &GoPkgResolver,
    under_gomod: bool,
    skip: &Ignore,
    result: &mut Vec<anyhow::Result<ListPackageResponse>>,
) {
    let workspace_root = pkgs.workspace_root();
    let is_under = under_gomod || pkgs.find_go_mod(dir).is_some();

    if is_under {
        let rel = dir.strip_prefix(workspace_root).unwrap_or(dir);
        // A package identifier, so `to_str` and not a lossy render, which could
        // give two directories the same `\u{FFFD}` name. The buildfile provider
        // has the same check.
        match rel.to_str() {
            Some(pkg) => result.push(Ok(ListPackageResponse {
                pkg: PkgBuf::from(pkg),
            })),
            // The message names the workspace root too: `CachedWalker::read_dir`
            // rejects non-UTF-8 names, so no component below the root can cause
            // this.
            None => {
                result.push(Err(anyhow::anyhow!(
                    "package path is not valid UTF-8: '{}' (under workspace root '{}')",
                    dir.display(),
                    workspace_root.display()
                )));
                // Stop here, or every descendant would report the same error.
                return;
            }
        }
    }

    // Read through the shared walker: an unchanged tree skips the `readdir`
    // syscall entirely (the cached listing is keyed by directory mtime). A
    // symlinked dir lists as `Symlink`, not `Dir`, so the walk does not enter it.
    let listing = match walker.read_dir(dir) {
        Ok(l) => l,
        Err(e) => {
            result.push(Err(e.context(format!("read_dir {}", dir.display()))));
            return;
        }
    };

    for entry in &listing.entries {
        if entry.kind != EntryKind::Dir {
            continue;
        }
        // Skip dirs whose name starts with `.` or `_`, and those that Go never
        // treats as packages. Comparing bytes is safe: `.` and `_` are ASCII, and
        // every byte of a multibyte UTF-8 character is >= 0x80.
        let bytes = entry.name.as_bytes();
        if matches!(bytes.first(), Some(b'.' | b'_')) || bytes == b"vendor" || bytes == b"testdata"
        {
            continue;
        }
        let entry_path = dir.join(&entry.name);
        let rel = entry_path
            .strip_prefix(workspace_root)
            .unwrap_or(&entry_path);
        if skip.prune_dir(&entry_path, rel) {
            continue;
        }
        collect_go_packages(walker, &entry_path, pkgs, is_under, skip, result);
    }
}

impl ProviderTrait for Provider {
    fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        self.inner.config(req)
    }

    fn list<'a>(
        &'a self,
        req: ListRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        self.inner.list(req, ctoken)
    }

    fn list_packages<'a>(
        &'a self,
        req: ListPackagesRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        self.inner.list_packages(req, ctoken)
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let mut resp = Arc::clone(&inner).handle_get(req).await?;
            // Here, every target this provider generates gets the runner. If each
            // place that builds a target set it, a new kind of target could miss
            // it without an error.
            inner.apply_runner(&mut resp.target_spec);
            // After the runner, which it reads: the probe's address names the
            // consumer's effective runner.
            apply_toolchain_probe(&mut resp.target_spec).map_err(GetError::Other)?;
            Ok(resp)
        })
    }

    fn probe<'a>(
        &'a self,
        req: ProbeRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        self.inner.probe(req, ctoken)
    }

    fn state_schema(&self) -> Option<hplugin::provider::StateSchema> {
        self.go_state_schema()
    }

    fn address_args(&self) -> Vec<String> {
        ADDRESS_ARGS.iter().map(|a| (*a).to_owned()).collect()
    }
}

/// Every arg the provider's addresses carry, which the engine accepts on any
/// of its targets. Which target takes which is `handle_get`'s to decide: an
/// arg a target does not read makes the address not found.
///
/// - `v`, `vp`, `race`, `debug`: a package target's variant
///   ([`VariantRef::to_args`]).
/// - `os`, `arch`: the toolchain download ([`toolchain`]).
/// - `go`, `goos`, `goarch`, `mod`, `var`: the shared build cache
///   ([`gocache`]).
/// - `tool`, `runner`: the toolchain probe ([`toolchain_probe`]).
const ADDRESS_ARGS: &[&str] = &[
    "v",
    "vp",
    factors::RACE_ARG,
    factors::DEBUG_ARG,
    "os",
    "arch",
    "go",
    "goos",
    "goarch",
    "mod",
    "var",
    "tool",
    "runner",
];

impl Provider {
    /// The go plugin's BUILD-file functions, `heph.go.*`. Built from the same
    /// options as the provider (the configured `gotool` is
    /// `gocache_addr`'s default), so a function and the targets the provider
    /// generates agree.
    pub fn functions(&self) -> Vec<PluginFnDef> {
        vec![
            PluginFnDef {
                name: "build_addr".to_string(),
                signature: FnSignature {
                    positional: vec![
                        Param::required("pkg", ParamType::String),
                        Param::optional("variant", ParamType::String, Value::String(String::new())),
                    ],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: "Build the address of a Go package's user-facing `build` target, as \
                  used in `deps`. `pkg` is a heph package path (e.g. \"mylib\", \
                  \"@heph/go/std/fmt\") or, starting with `./` or `../`, a path \
                  relative to the calling BUILD file's package. With a variant name, \
                  returns `//<pkg>:build@v=<variant>`. Omit `variant` (or pass \"\") \
                  to get the magic host-default target `//<pkg>:build` — a `group` \
                  that forwards to the first variant matching this machine's \
                  os/arch. The provider resolves the variant (and pins the defining \
                  package) when built."
                    .to_string(),
                func: Arc::new(BuildAddrFn),
            },
            PluginFnDef {
                name: "gocache_addr".to_string(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![
                        Param::optional("goos", ParamType::String, Value::String(String::new())),
                        Param::optional("goarch", ParamType::String, Value::String(String::new())),
                        Param::optional(
                            "gotool",
                            ParamType::String,
                            Value::String("host".to_string()),
                        ),
                        Param::optional(
                            "tags",
                            ParamType::list(ParamType::String),
                            Value::List(vec![]),
                        ),
                        Param::optional(
                            "goexperiment",
                            ParamType::list(ParamType::String),
                            Value::List(vec![]),
                        ),
                        Param::optional(
                            "gcflags",
                            ParamType::list(ParamType::String),
                            Value::List(vec![]),
                        ),
                        Param::optional(
                            "ldflags",
                            ParamType::list(ParamType::String),
                            Value::List(vec![]),
                        ),
                        Param::optional("race", ParamType::Bool, Value::Bool(false)),
                    ],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: "Address of the shared Go build cache (`GOCACHE`) for the calling \
                  BUILD file's module and the given variant factors — a `scratch` \
                  target, for use in a target's `scratch = [...]`. The module is \
                  taken from the nearest `go.mod` above the calling package, so a \
                  target gets the same cache the Go driver targets in that module \
                  already use. `goos`/`goarch` default to this machine's; `gotool` \
                  selects the toolchain (`\"host\"`, a pinned release like \
                  `\"1.27.0\"`, or a `//pkg:target`). Pass the same factors the \
                  variant uses, or the target will warm a different cache than the \
                  one it meant to share."
                    .to_string(),
                func: Arc::new(GocacheAddrFn {
                    default_gotool: self.inner.go_version.clone(),
                }),
            },
        ]
    }

    fn go_state_schema(&self) -> Option<hplugin::provider::StateSchema> {
        use hplugin::provider::{StateField, StateSchema};
        let field = |name: &str, ty: ParamType, doc: &str| StateField {
            name: name.to_string(),
            ty,
            doc: doc.to_string(),
            required: false,
        };
        Some(StateSchema {
            fields: vec![
                field(
                    "variants",
                    ParamType::map(variant::RawVariant::keyed_param_type()),
                    "Named Go build variants for this package (and its descendants, via \
                     closest-ancestor lookup). Maps a variant name to a static factor set: \
                     `goos`/`goarch` (required, unless inherited), plus optional `tags` \
                     (build tags), \
                     `goexperiment` (GOEXPERIMENT), `gcflags` (extra `go tool compile` flags), \
                     `ldflags` (extra `go tool link` flags) and `buildmode` \
                     (`exe`, the default, or `pie`). `inherit = \"OTHER\"` starts from \
                     another variant in the same `variants` map and overrides the fields \
                     given here (a list field replaces the inherited one, it does not \
                     append); cycles are an error. `exe` matches plain `go build`: on \
                     Linux it links a static binary with no interpreter, so it runs in a \
                     `FROM scratch` image; `pie` produces a position-independent executable, \
                     which on Linux always needs `/lib/ld-linux-<arch>.so.1` present. On \
                     darwin/arm64 the Go linker makes every executable PIE, so both modes \
                     land in the same place there. \
                     A user-facing target selects one with `@v=NAME`, resolving the closest \
                     ancestor package that defines that name; variants do NOT compound across \
                     the tree (each definition is self-contained).",
                ),
                field(
                    "go_codegen_root",
                    ParamType::Bool,
                    "Mark this package (and descendants) as a Go codegen root. Always applies \
                     to descendants, independent of `recursive`.",
                ),
                field(
                    "go_codegen_deps",
                    strs(),
                    "Extra dependencies (target addresses) injected into generated Go targets. \
                     Always applies to descendants, independent of `recursive`.",
                ),
                field(
                    "go_embed_deps",
                    strs(),
                    "Extra embed-only sources (target addresses) for `//go:embed`: staged \
                     for the compile but kept out of `_golist`, like targets labelled \
                     `go_embed_src`, for ones that don't carry the label. The closest \
                     declaring ancestor wins. Always applies to descendants, independent \
                     of `recursive`.",
                ),
                field(
                    "test",
                    ParamType::union(vec![ParamType::Bool, TestState::keyed_param_type()]),
                    "Test settings for this package. `test = False` skips its tests, \
                     `test = True` (or unset) runs them. \
                     The struct form configures the generated `test`/`xtest` run \
                     targets — and their `test_race`/`xtest_race` counterparts, which \
                     are the same targets built with the race detector — \
                     `env`/`runtime_env` (map[string]) and \
                     `pass_env`/`runtime_pass_env` (string | list[string]) set env, and \
                     `pre_run` (string | list[string]) runs shell lines before the test binary \
                     (switching the target to the bash driver), and `runner` (string) \
                     names an exec-runner target so the tests run inside a described \
                     environment — a devenv shell or a container — instead of on the \
                     bare host. The runner is a hashed dependency, so changing the \
                     environment re-keys every test under it. `resources` (the \
                     same map as `target()`'s, e.g. `{\"cpu\": 4, \"memory\": \"2G\"}`) \
                     is what each run target reserves from the engine's pools while \
                     its test binary runs — compiles, links and `build_test` keep the \
                     default; it moves no cache key, and states combine per pool, the \
                     deepest declaration winning. `gen` declares files the tests \
                     write: `out` (string | list[string]) is their patterns, relative \
                     to the package, and `env` (map[string]) the extra variables that \
                     make the tests write them. It adds a `test_gen` target, which runs \
                     the package's tests and writes those files back into the tree. \
                     `gen.variants` maps a variant name to an `out` and `env` of its \
                     own, for files that differ per variant. By default applies \
                     only to this package; set `recursive = True` to apply to \
                     descendant packages too.",
                ),
                field(
                    "lint",
                    ParamType::Bool,
                    "Lint settings for this package. `lint = False` drops its \
                     `lint-check`/`lint` targets, `lint = True` (or unset) keeps them — \
                     within a module that opts into linting at all with a golangci config \
                     at its go.mod root. Formatting (`format`/`format-check`) is a separate \
                     family and is unaffected. The internal per-variant `_lint-analyze` \
                     unit stays resolvable so packages that DO lint still get this one's \
                     facts for interprocedural analysis — it produces no user-visible \
                     diagnostics on its own. A race build (`race=1`) has no lint \
                     targets. By default applies only to this package; set \
                     `recursive = True` to apply to descendant packages too.",
                ),
                field(
                    "link",
                    LinkState::keyed_param_type(),
                    "Link settings for a `main` package's `build` (binary) target. \
                     `flags` are passed to `go tool link` after the variant's `ldflags`, \
                     one entry per argument, as written: nothing splits or expands them, \
                     so write `[\"-X\", \"main.v=1\"]`, and stamp another target's output \
                     with `${read://pkg:name}` (hashed) or `${runtime_read://pkg:name}` \
                     (not hashed). `deps` are target addresses staged into the link \
                     sandbox (hashed inputs), as a list of addresses or a \
                     `{group: [addr, …]}` map to name dep groups. `runtime_deps` is \
                     refused: use `${runtime_read://…}` in a flag. By default applies \
                     only to this package; set `recursive = True` to apply to descendant \
                     packages too.",
                ),
                field(
                    "recursive",
                    ParamType::Bool,
                    "Apply this state's config (the `test` toggle/struct, the `lint` toggle \
                     and `link = {...}`) \
                     to descendant packages, not just the exact declaring package. \
                     `go_codegen_root`/`go_codegen_deps` are unaffected — they always \
                     apply to descendants.",
                ),
            ],
        })
    }
}

/// `heph.go.build_addr(pkg, variant)`: the address of a Go package's user-facing
/// `build` target, as the canonical string `//<pkg>:build@v=<variant>`.
///
/// `pkg` is the package of the addr: `"mylib"`, `"@heph/go/std/fmt"` or a
/// thirdparty `@heph/go/thirdparty/…@v` path. A path that starts with `./` or
/// `../` is relative to the calling BUILD file's package.
///
/// The function only builds the string. The provider resolves the variant, and
/// pins the package that defines it, at get time.
struct BuildAddrFn;

impl BuildAddrFn {
    fn arg_str<'a>(args: &'a FnArgs, idx: usize, name: &str) -> anyhow::Result<&'a str> {
        let v = args
            .named
            .get(name)
            .or_else(|| args.positional.get(idx))
            .ok_or_else(|| anyhow::anyhow!("heph.go.build_addr: missing `{name}` argument"))?;
        match v {
            Value::String(s) => Ok(s.as_str()),
            other => anyhow::bail!("heph.go.build_addr: `{name}` must be a string, got {other:?}"),
        }
    }

    /// Optional string arg: `None` when absent, error when present but non-string.
    fn opt_arg_str<'a>(
        args: &'a FnArgs,
        idx: usize,
        name: &str,
    ) -> anyhow::Result<Option<&'a str>> {
        match args.named.get(name).or_else(|| args.positional.get(idx)) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.as_str())),
            Some(other) => {
                anyhow::bail!("heph.go.build_addr: `{name}` must be a string, got {other:?}")
            }
        }
    }
}

/// `heph.go.gocache_addr(...)`: the module's shared `GOCACHE` address.
///
/// Holds the configured default toolchain because a [`FnCallContext`] gives only
/// the calling package and root.
struct GocacheAddrFn {
    /// The plugin's configured `gotool`, so an unqualified call agrees with what
    /// the generated Go targets in this workspace actually use.
    default_gotool: String,
}

impl GocacheAddrFn {
    fn str_named(args: &FnArgs, name: &str, default: &str) -> anyhow::Result<String> {
        match args.named.get(name) {
            None | Some(Value::String(_)) => match args.named.get(name) {
                Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
                _ => Ok(default.to_string()),
            },
            Some(other) => {
                anyhow::bail!("heph.go.gocache_addr: `{name}` must be a string, got {other:?}")
            }
        }
    }

    fn list_named(args: &FnArgs, name: &str) -> anyhow::Result<Vec<String>> {
        match args.named.get(name) {
            None => Ok(vec![]),
            Some(Value::List(items)) => items
                .iter()
                .map(|v| match v {
                    Value::String(s) => Ok(s.clone()),
                    other => anyhow::bail!(
                        "heph.go.gocache_addr: `{name}` must be a list of strings, got {other:?}"
                    ),
                })
                .collect(),
            Some(other) => {
                anyhow::bail!("heph.go.gocache_addr: `{name}` must be a list, got {other:?}")
            }
        }
    }
}

#[async_trait]
impl PluginFn for GocacheAddrFn {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let goos = Self::str_named(&args, "goos", hcore::htplatform::os())?;
        let goarch = Self::str_named(&args, "goarch", hcore::htplatform::arch())?;
        let gotool = Self::str_named(&args, "gotool", &self.default_gotool)?;
        let race = match args.named.get("race") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                anyhow::bail!("heph.go.gocache_addr: `race` must be a bool, got {other:?}")
            }
        };
        // Built through `Factors` rather than by hand, so this function and the
        // drivers cannot disagree about what a variant is.
        let factors = crate::plugingo::factors::Factors {
            goos: goos.clone(),
            goarch: goarch.clone(),
            build_tags: Self::list_named(&args, "tags")?,
            goexperiment: Self::list_named(&args, "goexperiment")?,
            gcflags: Self::list_named(&args, "gcflags")?,
            ldflags: Self::list_named(&args, "ldflags")?,
            buildmode: Default::default(),
            race,
            // The debug tree's cache is reached only by `test_debug`'s own
            // archives, never named from a BUILD file.
            debug: false,
        };
        let key = crate::plugingo::gocache::GocacheKey {
            // The workspace root of the call context, not the provider's: a
            // BUILD file is evaluated against the root that loaded it, and a
            // function may read only its arguments, `pkg` and `root`. The
            // provider's resolver memoizes for the provider's root, so each
            // call makes its own.
            module: module_of_pkg(
                &hmodel::htpkg::PkgBuf::from(ctx.pkg),
                &GoPkgResolver::new(ctx.root.to_path_buf()),
            ),
            go_version: gotool,
            goos,
            goarch,
            variant: factors.variant_id(),
        };
        Ok(Value::String(key.addr().format()).into())
    }
}

#[async_trait]
impl PluginFn for BuildAddrFn {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let pkg = Self::arg_str(&args, 0, "pkg")?;
        let v = Self::opt_arg_str(&args, 1, "variant")?.unwrap_or("");

        let pkg = if pkg == "." || pkg == ".." || pkg.starts_with("./") || pkg.starts_with("../") {
            join_rel_checked_pkg(ctx.pkg, pkg)
                .with_context(|| format!("heph.go.build_addr: resolving relative pkg `{pkg}`"))?
        } else {
            pkg.to_string()
        };

        // With a variant name, a user-facing `build` target carries only `v` (the
        // provider resolves the closest variant and fills in `vp` when built).
        // Without one, return the host-default `//<pkg>:build`. The provider
        // serves that bare addr as a `group` that forwards to the first variant
        // matching this machine's os/arch.
        let addr_args = if v.is_empty() {
            BTreeMap::new()
        } else {
            BTreeMap::from([("v".to_string(), v.to_string())])
        };
        let addr = Addr::new(PkgBuf::from(pkg), "build".to_string(), addr_args);
        Ok(Value::String(addr.format()).into())
    }
}

/// Drivers whose spec accepts a `runner` field. Any other driver rejects the
/// unknown key, so a target of it with a `runner` would not parse. They do not
/// need one: `go.toolchain`, `http_fetch` and `textfile` fetch or write bytes
/// and run no toolchain.
pub(crate) const RUNNER_AWARE_DRIVERS: &[&str] = &[
    "bash",
    "exec",
    toolchain::HOST_TOOLCHAIN_DRIVER,
    toolchain_probe::PROBE_DRIVER,
    "go.golist",
    "go.compile",
    "go.link",
    "go.download",
    "go.lint",
    crate::plugingo::driver_lint_facts::DRIVER_LINT_FACTS,
    crate::plugingo::driver_lint_std_facts::DRIVER_LINT_STD_FACTS,
    "go.format",
    "go.format_check",
];

impl ProviderInner {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        // Empty local name: the provider is reachable as the plugin itself.
        Ok(ConfigResponse {
            name: String::new(),
        })
    }

    fn list<'a>(
        &'a self,
        req: ListRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        Box::pin(async move {
            let empty = || {
                Ok(Box::new(std::iter::empty())
                    as Box<
                        dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                    >)
            };

            let kind = match self.pkgs.decode(&req.package) {
                Some(k) => k,
                None => return empty(),
            };
            let cx = list_context(
                &kind,
                &req.states,
                req.package.as_str(),
                self.runner.is_some(),
            );

            // A first-party package inside a skipped subtree lists nothing. The
            // package walk (`collect_go_packages`) prunes the same subtrees.
            if matches!(&*kind, GoPackageKind::FirstParty { .. })
                && self
                    .skip
                    .try_prunes_package(&self.workspace_root, Path::new(req.package.as_str()))?
            {
                return empty();
            }

            // Every build/list target takes a variant. Which variants it lists
            // depends on its kind:
            //   - **entry / binary** targets (`build`, `test`, `lint`, …) list the
            //     *ancestry* variants: those of this package and its ancestors in
            //     the module, which a user can select at this package.
            //   - **library / intermediate** targets (`build_lib`, `_golist`, …)
            //     list the *universe*: every variant of the module (fetched via
            //     `states_under`). It includes a variant declared at a sibling
            //     package, which a consumer in another subtree pins with `vp`.
            // A package with no variants in scope lists no build targets: there is
            // no implicit default variant.
            let module_root = module_root_rel(&kind, &self.workspace_root);
            let ancestry_pairs = variant::ancestry_variants_with_factors(&req.states, &module_root);
            let ancestry: Vec<VariantRef> = ancestry_pairs.iter().map(|(v, _)| v.clone()).collect();
            // `test`/`xtest` run the built binary, so they list only for the
            // ancestry variants whose `goos`/`goarch` match this machine.
            // `build_test`/`build_xtest` can cross-compile, so they list
            // whatever the platform.
            let ancestry_host: Vec<VariantRef> = ancestry_pairs
                .iter()
                .filter(|(_, f)| f.is_host())
                .map(|(v, _)| v.clone())
                .collect();
            // First-party libs enumerate the module universe; stdlib/thirdparty
            // (rarely listed directly, and always consumed with a `vp` pin) fall
            // back to ancestry.
            let universe = if matches!(&*kind, GoPackageKind::FirstParty { .. }) {
                // `states_under` matches by path prefix, so it also returns the
                // states of modules nested in this one. Their variants belong to
                // another module's targets, so keep only this module's states.
                let module_states: Vec<State> = req
                    .executor
                    .states_under(&hmodel::htpkg::PkgBuf::from(module_root.as_str()))
                    .await?
                    .into_iter()
                    .filter(|s| pkg_in_module(s.package.as_str(), &module_root, &self.pkgs))
                    .collect();
                variant::universe_variants(&module_states)?
            } else {
                ancestry.clone()
            };
            let vrefs_for = |name: &str| -> &[VariantRef] {
                if is_run_test_target_name(name) {
                    &ancestry_host
                } else if is_entry_target_name(name) {
                    &ancestry
                } else {
                    &universe
                }
            };

            let push_names = |addrs: &mut Vec<Addr>, names: &[&str]| {
                for name in names {
                    for vref in vrefs_for(name) {
                        addrs.push(Addr::new(
                            req.package.clone(),
                            (*name).to_string(),
                            vref.to_args(),
                        ));
                    }
                }
            };

            let mut addrs: Vec<Addr> = Vec::new();
            match &*kind {
                GoPackageKind::Stdlib { .. } => {
                    push_names(&mut addrs, &["_golist", "build_lib"]);
                }
                GoPackageKind::ThirdParty { subpath, .. } => {
                    push_names(&mut addrs, &["_golist", "build_lib"]);
                    // The `download` target lives at the module root only and is
                    // variant-independent (one per module@version).
                    if subpath.is_empty() {
                        addrs.push(Addr::new(
                            req.package.clone(),
                            "download".to_string(),
                            Default::default(),
                        ));
                    }
                }
                GoPackageKind::FirstParty {
                    module_root: module_dir,
                    ..
                } => {
                    // Lint/format targets exist only for modules that opt in with a
                    // golangci config at the go.mod root. `get` has the same
                    // check, so without it here the list would name targets that
                    // resolve to NotFound.
                    let module_lints = self.golangci_config_addr(module_dir).is_some();
                    let lint_enabled =
                        module_lints && !pick_lint_skip(&req.states, req.package.as_str());
                    let skip_tests = pick_test_skip(&req.states, req.package.as_str());
                    push_names(&mut addrs, &["_golist", "build_lib", "build"]);
                    // Host-default `build` (bare, no `@v`): a `group` that forwards
                    // to the first host-matching variant. Listed only when such a
                    // variant exists in ancestry.
                    if !ancestry_host.is_empty() {
                        addrs.push(Addr::new(
                            req.package.clone(),
                            "build".to_string(),
                            Default::default(),
                        ));
                    }
                    // Both families have one bare addr per package, not one per
                    // variant. Formatting is syntactic, so no variant changes it
                    // (`VARIANT_FREE_TARGET_NAMES`). `lint-check` and `lint`
                    // combine the analysis of every ancestry variant
                    // (`VARIANT_AGGREGATE_TARGET_NAMES`). The per-variant
                    // `_lint-analyze` is internal, a dep of those two, so it is
                    // not listed.
                    //
                    // `lint = False` in a provider_state drops `lint-check` and
                    // `lint` only. Formatting is a separate tool, so its targets
                    // stay as long as the module opted in.
                    let listed = VARIANT_AGGREGATE_TARGET_NAMES
                        .iter()
                        .filter(|_| lint_enabled)
                        .chain(VARIANT_FREE_TARGET_NAMES.iter().filter(|_| module_lints));
                    for name in listed {
                        addrs.push(Addr::new(
                            req.package.clone(),
                            (*name).to_string(),
                            Default::default(),
                        ));
                    }
                    if !skip_tests {
                        push_names(
                            &mut addrs,
                            &[
                                "build_test",
                                "test",
                                "build_xtest",
                                "xtest",
                                // The runnable test targets with the race
                                // detector. Like `test`/`xtest`, they run the
                                // binary, so they list only for host-matching
                                // variants (`is_run_test_target_name`).
                                "test_race",
                                "xtest_race",
                            ],
                        );
                        // The entrypoint families list for host variants only,
                        // like the `test`/`xtest` targets. An entrypoint cannot
                        // run under an exec runner, so a package whose tests have
                        // one lists none.
                        if cx.entrypoint_families {
                            push_names(&mut addrs, target_attached::FAMILY_NAMES);
                        }
                        let gen_args = test_gen::listed_args(
                            &req.states,
                            req.package.as_str(),
                            &module_root,
                            &self.heph_prefixes,
                            !ancestry_host.is_empty(),
                        );
                        addrs.extend(gen_args.into_iter().map(|args| {
                            Addr::new(req.package.clone(), TEST_GEN.to_string(), args)
                        }));
                    }
                }
            }

            // Facts come from the same constants the spec builders use, so a
            // selector decides from here without a `_golist` per candidate. All
            // the variants share a few distinct (name, bare) pairs, so build the
            // facts of each pair once and share their `Arc`s.
            let mut known: Vec<((String, bool), ListedFacts)> = Vec::new();
            let responses: Vec<anyhow::Result<ListResponse>> = addrs
                .into_iter()
                .map(|addr| {
                    let bare = addr.args.is_empty();
                    let facts = match known
                        .iter()
                        .find(|((n, b), _)| *b == bare && *n == addr.name)
                    {
                        Some((_, facts)) => facts.clone(),
                        None => {
                            let facts = listed::facts(&addr.name, bare, cx);
                            known.push(((addr.name.clone(), bare), facts.clone()));
                            facts
                        }
                    };
                    Ok(ListResponse::with_facts(addr, facts))
                })
                .collect();
            Ok(Box::new(responses.into_iter())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                >)
        })
    }

    fn list_packages<'a>(
        &'a self,
        req: ListPackagesRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        Box::pin(async move {
            let prefix = req.prefix.as_str();

            // Can't enumerate stdlib or thirdparty packages
            if prefix.starts_with("@heph/go/") {
                return Ok(Box::new(std::iter::empty())
                    as Box<
                        dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                    >);
            }

            let search_dir = if prefix.is_empty() {
                self.workspace_root.clone()
            } else {
                self.workspace_root.join(prefix)
            };

            // The walk prunes only what is below `search_dir`, so check that one
            // here. The walk's `prune_dir` also cannot fail: a skip set that does
            // not compile fails here, and there it would prune nothing.
            if !search_dir.exists()
                || self
                    .skip
                    .try_prunes_package(&self.workspace_root, Path::new(prefix))?
            {
                return Ok(Box::new(std::iter::empty())
                    as Box<
                        dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                    >);
            }

            let packages = hcore::blocking::run(
                enclose!((self.pkgs => pkgs, self.skip => skip, self.walker => walker) move || {
                    let mut packages = Vec::new();
                    collect_go_packages(&walker, &search_dir, &pkgs, false, &skip, &mut packages);
                    packages
                }),
            )
            .await;

            Ok(Box::new(packages.into_iter())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                >)
        })
    }

    fn probe<'a>(
        &'a self,
        _req: ProbeRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async move { Ok(ProbeResponse { states: vec![] }) })
    }
}

/// Shared through `libs_cache`: a caller that needs to add to `libs` copies it.
#[derive(Debug)]
struct TransitiveDeps {
    /// `(import_path, build_lib_addr)` for every reachable dep (for importcfg).
    libs: Vec<(String, Addr)>,
}

/// Pick the closest (deepest) ancestor `provider_state(provider="go", ...)` that
/// has `go_codegen_root=True` and whose package is a prefix of `addr_pkg`.
///
/// Engine pre-filters states by provider name, so callers only see Go states.
fn pick_codegen_root(states: &[State]) -> Option<&State> {
    states
        .iter()
        .filter(|s| matches!(s.state.get("go_codegen_root"), Some(Value::Bool(true))))
        .max_by_key(|s| s.package.as_str().len())
}

/// Every target name that exists only to support `go test`. When
/// `pick_test_skip` disables a package's tests, neither `list` nor `get` serves
/// these.
const TEST_TARGET_NAMES: &[&str] = &[
    "test",
    "xtest",
    "test_race",
    "xtest_race",
    TEST_GEN,
    XTEST_BINARY_TARGET,
    // The entrypoint families (`target_attached::FAMILY_NAMES`).
    "test_run",
    "test_file",
    "test_debug",
    "bench_run",
    "xtest_run",
    "xtest_file",
    "xtest_debug",
    "xbench_run",
    "build_test",
    "build_xtest",
    "build_test_lib",
    "build_xtest_lib",
    "build_testmain_lib",
    "build_xtestmain_lib",
    "testmain",
    "xtestmain",
    // The lint units of a package's tests: `test = False` drops them with the
    // rest, and the lint gate then reads the plain unit alone.
    crate::plugingo::driver_lint::ANALYZE_TEST_TARGET,
    crate::plugingo::driver_lint::ANALYZE_XTEST_TARGET,
];

fn is_test_target_name(name: &str) -> bool {
    TEST_TARGET_NAMES.contains(&name)
}

/// The target that a race test target runs with the race detector on: `test` for
/// `test_race`, `xtest` for `xtest_race`.
///
/// `test_race` is `test` with the `race` factor set, and the ordinary code path
/// builds its spec. Every dependency address of that spec carries `race=1`, so
/// the whole graph beneath it (first-party, thirdparty, stdlib) resolves to
/// race-instrumented archives, separate from the ordinary ones.
///
/// It has its own *name*, not an addr arg on `test`, because race is opt-in. It
/// is several times slower to build and to run, so a user must ask for it.
fn race_entry_base(name: &str) -> Option<&'static str> {
    match name {
        "test_race" => Some("test"),
        "xtest_race" => Some("xtest"),
        _ => None,
    }
}

/// Import paths a link needs on top of what the source graph reveals: cmd/go's
/// `LinkerDeps`, for the builds heph has (no msan, asan or coverage).
///
/// Everything links `runtime`. Most imports reach it. A program without
/// imports, or with only imports such as `unsafe`, `cmp` or `unicode/utf8`,
/// gets it from here alone, and does not link without it.
/// cmd/go adds `math` on arm, for GOARM=5 without floating point hardware. It
/// is left out here, since it would move the key of every arm program that does
/// not import it.
///
/// `runtime/race` holds the prebuilt TSan runtime that the instrumentation
/// calls link to, but **nothing imports it**: `go build -race` adds it to the
/// link itself. This provider's closure walk follows only imports, so without
/// this entry the race link fails on undefined `__tsan_*` symbols. As an
/// *import*, and not an archive appended at link time, it takes the normal
/// stdlib path, which brings its own imports too.
///
/// Where race needs cgo (everywhere but darwin, see [`factors::cgo_required`]),
/// `runtime/cgo` is needed as well. `runtime/race` is a cgo package there, and
/// its only *listed* import is the pseudo-package `C`, which the walk drops along
/// with `unsafe`. The go command adds the import of `runtime/cgo` itself, so no
/// source shows it.
fn linker_imports(factors: &Factors) -> Vec<String> {
    let mut imports = vec!["runtime".to_string()];
    if factors.race {
        imports.push("runtime/race".to_string());
    }
    if factors::cgo_required(&factors.goos, factors.race) {
        imports.push("runtime/cgo".to_string());
    }
    imports
}

/// User-facing **entry / binary** target names. A user selects a variant on them
/// directly: bare `@v`, resolved among the package and its ancestors in the
/// module (*ancestry*). Every other target is a **library / intermediate**: it
/// carries `vp`, resolved among all the variants of the module (*universe*).
/// `list` uses this to choose which variants to list for a target name.
///
/// `format`/`format-check` are absent: formatting is syntactic, so no variant
/// changes it (see [`VARIANT_FREE_TARGET_NAMES`]). `lint-check`/`lint` are absent
/// too: they combine every ancestry variant, so none is selected on them (see
/// [`VARIANT_AGGREGATE_TARGET_NAMES`]).
fn is_entry_target_name(name: &str) -> bool {
    matches!(
        name,
        "build" | "test" | "xtest" | "test_race" | "xtest_race"
    )
}

/// **Runnable** test target names: those that run the built test binary, while
/// `build_test`/`build_xtest` only compile it. `list` names them only for the
/// host `goos`/`goarch`, since a test binary built for another platform can't run
/// here. The entrypoint families run the same binary, so they are included.
fn is_run_test_target_name(name: &str) -> bool {
    matches!(name, "test" | "xtest" | "test_race" | "xtest_race")
        || target_attached::family(name).is_some()
}

/// Workspace-relative go.mod directory of a decoded package (`""` for a root
/// module, `"go"` for `go/go.mod`, etc.). Two packages belong to the *same* Go
/// module iff this matches. Comparing path prefixes is wrong: a package can be
/// below a module root and belong to a *nested* module with its own `go.mod`.
fn module_root_rel(kind: &GoPackageKind, workspace_root: &Path) -> String {
    match kind {
        GoPackageKind::FirstParty { module_root, .. }
        | GoPackageKind::ThirdParty { module_root, .. } => module_root
            .strip_prefix(workspace_root)
            .unwrap_or(module_root)
            .to_string_lossy()
            .into_owned(),
        GoPackageKind::Stdlib { .. } => String::new(),
    }
}

/// The Go module a package belongs to, workspace-relative, for selecting that
/// module's shared `GOCACHE` (`plugingo::gocache`). `""` for the root module,
/// for stdlib, and for anything that does not decode as a Go package. Those use
/// the cache that belongs to no module, not that of the module that asks.
///
/// `GoPkgResolver::decode` is memoized. Building specs is a hot path, and this
/// costs it a map lookup, not a `go.mod` walk per target.
fn module_of_pkg(pkg: &hmodel::htpkg::PkgBuf, pkgs: &GoPkgResolver) -> String {
    pkgs.decode(pkg)
        .map(|k| module_root_rel(&k, pkgs.workspace_root()))
        .unwrap_or_default()
}

/// Whether `pkg` (a Go import package) belongs to the module rooted at
/// `target_module_root` (workspace-relative), by its nearest `go.mod`. It keeps
/// `vp` and the listed library variants to the target's own module, so the
/// variants of a nested module never apply to it.
fn pkg_in_module(pkg: &str, target_module_root: &str, pkgs: &GoPkgResolver) -> bool {
    match pkgs.decode(&hmodel::htpkg::PkgBuf::from(pkg)) {
        Some(kind) => module_root_rel(&kind, pkgs.workspace_root()) == target_module_root,
        None => false,
    }
}

/// Spec for the host-default `build` (bare `//pkg:build`): a `group` target
/// that re-exports the outputs of the concrete `build@v=<variant>` it forwards to.
fn magic_build_group_spec(addr: Addr, target: &Addr) -> hplugin::provider::TargetSpec {
    let config = HashMap::from([(
        "deps".to_string(),
        Value::List(vec![Value::String(target.format())]),
    )]);
    hplugin::provider::TargetSpec {
        addr,
        driver: hbuiltins::plugingroup::DRIVER_NAME.to_string(),
        config,
        ..Default::default()
    }
}

/// Targets handled by `handle_get` *before* the `_golist` resolve (no go list
/// needed): the golist target itself, the go.mod copy, and the module download.
const SPECIAL_TARGET_NAMES: &[&str] = &["_golist", "_go_mod", "download"];

/// Non-test first-party/thirdparty target names this provider owns and resolves
/// through `_golist` (see the `match addr.name` arms in `handle_get`).
const GOLIST_TARGET_NAMES: &[&str] = &[
    "build_lib",
    "build",
    "_lint-analyze",
    crate::plugingo::driver_lint_facts::LINT_FACTS_TARGET,
];

/// The targets of a first-party package that another package's targets depend
/// on when it imports it: its listing and lib, its lint facts (from
/// `_lint-analyze` in a module that lints, see
/// [`ProviderInner::lint_facts_addr`]), and its module's files.
const IMPORTED_TARGET_NAMES: &[&str] = &[
    "_golist",
    "_go_mod",
    "build_lib",
    "_lint-analyze",
    crate::plugingo::driver_lint_facts::LINT_FACTS_TARGET,
];

/// Target names this provider owns that are **variant-free**: they carry no `@v`
/// / `@vp` and are handled before variant resolution.
///
/// Formatting is syntactic: gofmt/gofumpt/goimports never look at
/// `GOOS`/`GOARCH`/build tags. So these targets take their files from disk (every
/// `*.go` in the package dir), not from the `_golist` of a variant. A per-variant
/// `format` would have three problems:
///
/// - It would skip, without a message, the files that the variant's build
///   constraints exclude: `foo_windows.go` needs a windows variant.
/// - N variants would run N almost identical jobs.
/// - Several variants would claim the same `codegen = in_place` source paths.
///
/// The lint targets are *not* in here. They carry no variant either, but they
/// depend on the analysis units of each variant (see
/// [`VARIANT_AGGREGATE_TARGET_NAMES`]).
const VARIANT_FREE_TARGET_NAMES: &[&str] = &["format", "format-check"];

/// Target names that carry no `@v`/`@vp` themselves but **depend on every
/// ancestry variant**: one bare addr per package, which combines the analysis
/// units of N variants.
///
/// Lint *rules* do not depend on the variant, but what they analyze does.
/// `_lint-analyze` type-checks the package, and a typed package only exists per
/// `(GOOS, GOARCH, tags)`: `foo_linux.go` and `foo_windows.go` redeclare each
/// other's symbols, and their imports differ. Facts are per variant for the same
/// reason. So each variant has its own analysis unit, and the user-facing check
/// (`lint-check`) and fixer (`lint`) combine them.
///
/// A `lint` of one selected variant would have two problems:
///
/// - It would skip, without a message, a file that the variant's build
///   constraints exclude (`foo_windows.go` on a run of the host variant).
/// - The N fixers would each declare the same `codegen = in_place` source paths,
///   and could rewrite one file at the same time. One fixer claims each path
///   once.
const VARIANT_AGGREGATE_TARGET_NAMES: &[&str] = &["lint-check", "lint"];

/// Whether `name` is one of the per-variant lint units (an analyze unit, or a
/// package's `_lint-facts`), which exist only for an ordinary build: a race
/// build (`race=1`) has no lint, as golangci-lint lints only the ordinary one,
/// so they are not found under race. Neither is the standard library's facts
/// target (see `driver_lint_std_facts`).
fn is_lint_unit_name(name: &str) -> bool {
    crate::plugingo::driver_lint::LintVariant::from_analyze_target_name(name).is_some()
        || name == crate::plugingo::driver_lint_facts::LINT_FACTS_TARGET
}

/// Workspace-relative package of heph's own go/analysis unitchecker binary
/// (`heph-govet`), built as an ordinary `build` (package main) target like any
/// other first-party binary. It exists only in heph's repo. Every other workspace
/// uses the plugin's own (see [`govet`]).
#[cfg(test)]
const GOVET_TOOL_PKG: &str = "tools/heph-govet";
/// The `govet` option heph's own repo (and this crate's tests) uses: build the
/// tool from source rather than use the plugin's own.
#[cfg(test)]
const GOVET_SOURCE_ADDR: &str = "//tools/heph-govet:build";

/// First-party iff the dep package is neither stdlib (`@heph/go/std/…`) nor
/// thirdparty (`…@heph/go/thirdparty/…`). `go_lint` generates facts deps only
/// for first-party packages. Std and thirdparty packages give type info (export
/// data) through their `build_lib` archives, but are not linted. So an
/// interprocedural analyzer follows a call into a first-party package, and does
/// not follow one into a std or thirdparty package.
fn is_firstparty_pkg(pkg: &str) -> bool {
    !pkg.starts_with("@heph/go/std/") && !pkg.contains("@heph/go/thirdparty/")
}

/// Whether this provider owns `name`: whether it is one of the go targets it can
/// generate.
fn is_known_go_target_name(name: &str) -> bool {
    SPECIAL_TARGET_NAMES.contains(&name)
        || GOLIST_TARGET_NAMES.contains(&name)
        || VARIANT_FREE_TARGET_NAMES.contains(&name)
        || VARIANT_AGGREGATE_TARGET_NAMES.contains(&name)
        || name == LINT_INSPECT_TARGET
        || TEST_TARGET_NAMES.contains(&name)
}

/// The lib of P (the current package) the external tests see when the
/// choice does not depend on P's in-package tests or the xtest's imports:
/// [`ProviderInner::xtest_p_lib_name`] makes the full choice and defers here.
///
/// The importcfg of the xtest binary must name the SAME .a for P that the
/// compile of xtest_lib used. Otherwise the linker rejects the fingerprint
/// mismatch.
///
/// - GoFiles non-empty → `build_lib` (normal). With no in-package tests it is
///   P's test variant. With them, it is the fallback for the xtest cycle
///   documented on `build_xtest`, where all consumers of P use the normal lib.
/// - GoFiles empty, TestGoFiles non-empty → `build_test_lib`. Such a package has
///   no normal lib, so the lib with its tests is the only one. No cycle is
///   possible, because nothing else in the build can import P: it has no
///   buildable non-test sources.
/// - both empty (xtest-only) → `None`. P has no lib at all, and no declaration
///   that the xtest source could use.
fn pick_xtest_p_lib_name(pkg: &GoPackage) -> Option<&'static str> {
    if !pkg.go_files.is_empty() {
        Some("build_lib")
    } else if !pkg.test_go_files.is_empty() {
        Some("build_test_lib")
    } else {
        None
    }
}

/// The lib of P (the current package) its external test package is linted
/// against: P's test variant (`p [p.test]`, `build_test_lib`) whenever P has
/// in-package test files, as `go vet` and golangci-lint type-check it, so the
/// external tests see what an `export_test.go` exports. Without in-package
/// tests the test variant is the plain package: [`pick_xtest_p_lib_name`].
///
/// `build_xtest_lib` makes the same choice except in the xtest cycle, where it
/// keeps the plain lib so that the link agrees
/// ([`ProviderInner::xtest_p_lib_name`]). Lint only type-checks, so it needs
/// no such exception.
///
/// The other imports keep their plain libs and facts. When an import itself
/// imports P, `go vet` recompiles that import against P's test variant, and
/// heph type-checks against the plain one. That is safe: the test variant only
/// adds declarations, so it has every name in P that the import's export data
/// refers to.
fn lint_xtest_p_lib_name(pkg: &GoPackage) -> Option<&'static str> {
    if pkg.test_go_files.is_empty() {
        pick_xtest_p_lib_name(pkg)
    } else {
        Some("build_test_lib")
    }
}

/// The lint units `go list -test` reports for `pkg`, in that order: the
/// plain package when it has files of its own, `p [p.test]` when it has
/// in-package tests and `p_test` when it has external ones. `tests` false keeps
/// the plain unit alone.
fn lint_units(pkg: &GoPackage, tests: bool) -> Vec<LintVariant> {
    [
        (LintVariant::Plain, &pkg.go_files, true),
        (LintVariant::Test, &pkg.test_go_files, tests),
        (LintVariant::Xtest, &pkg.xtest_go_files, tests),
    ]
    .into_iter()
    .filter(|(_, files, on)| *on && !files.is_empty())
    .map(|(unit, _, _)| unit)
    .collect()
}

/// Return true if the closest `test` state applying to `addr_pkg` disables tests
/// via `test = False`. Like the other per-package knobs, a `test` state applies
/// to its exact package by default and reaches descendants only when it carries
/// `recursive = True`. A deeper state overrides a shallower one completely: a
/// `test = True` (or the struct form, which implies tests run) closer to the
/// target enables tests that a recursive ancestor disabled.
pub(crate) fn pick_test_skip(states: &[State], addr_pkg: &str) -> bool {
    state_disables(states, addr_pkg, "test")
}

/// Return true if the closest `lint` state applying to `addr_pkg` disables lint
/// via `lint = False`, dropping the package's `lint-check`/`lint` targets. Same
/// scoping rules as [`pick_test_skip`].
///
/// The internal per-variant `_lint-analyze` unit stays resolvable: an importer
/// that does lint reads this package's `lint.facts` for interprocedural
/// analysis. The importer cannot know that lint is off here, because the provider
/// sees only the states of a target's own ancestry. The unit alone reports
/// nothing to the user.
fn pick_lint_skip(states: &[State], addr_pkg: &str) -> bool {
    state_disables(states, addr_pkg, "lint")
}

/// True when the closest state that carries `key` sets it to the bool `False`.
/// Any other value (`True`, or the struct form `test` accepts) leaves the family
/// enabled.
fn state_disables(states: &[State], addr_pkg: &str, key: &str) -> bool {
    let Some(state) = applicable_states(states, addr_pkg, key).into_iter().last() else {
        return false;
    };
    matches!(state.state.get(key), Some(Value::Bool(false)))
}

/// The struct form of `test`, as one state writes it. It cannot disable tests:
/// the bool `test = False` does that. The run target's driver resolves the
/// references in the [`Deferred`] fields.
#[derive(SpecStruct)]
struct TestState {
    env: BTreeMap<String, Deferred<String>>,
    pass_env: Vec<String>,
    runtime_env: BTreeMap<String, Deferred<String>>,
    runtime_pass_env: Vec<String>,
    pre_run: Vec<Deferred<String>>,
    runner: Option<String>,
    /// Kept raw: states merge per pool, then [`check_test_resources`] parses
    /// the result.
    #[spec(parse = as_is, ty = hplugin::driver::Resources::spec_param_type())]
    resources: Option<Value>,
    /// `test_gen::gen_of` alone reads it: a mistake in it is `test_gen`'s to
    /// report, and must not break `test`.
    #[spec(rename = "gen", parse = unread, ty = test_gen::GenState::keyed_param_type())]
    #[expect(dead_code, reason = "only its key and its type are used")]
    test_gen: (),
}

fn as_is(v: &Value) -> anyhow::Result<Option<Value>> {
    Ok(Some(v.clone()))
}

fn unread(_: &Value) -> anyhow::Result<()> {
    Ok(())
}

/// Whether a state's per-package config also applies to descendant packages
/// (`recursive = True`). The engine passes only the states of the target's
/// package and of its ancestors, so no caller checks that.
fn state_is_recursive(state: &State) -> bool {
    matches!(state.state.get("recursive"), Some(Value::Bool(true)))
}

/// Whether a state's per-package config (the `test = {...}` struct and
/// `link = {...}`) applies to `addr_pkg`. By default config applies only to the
/// exact declaring package; `recursive = True` extends it to all descendants.
fn state_applies_to(state: &State, addr_pkg: &str) -> bool {
    state.package.as_str() == addr_pkg || state_is_recursive(state)
}

/// Return the `states` that apply to `addr_pkg` (exact package, or `recursive`
/// ancestors) and carry `key`, sorted shallow->deep so the closest declaration
/// is applied last and wins on conflicting map keys.
pub(crate) fn applicable_states<'a>(
    states: &'a [State],
    addr_pkg: &str,
    key: &str,
) -> Vec<&'a State> {
    let mut out: Vec<&State> = states
        .iter()
        .filter(|s| state_applies_to(s, addr_pkg) && s.state.contains_key(key))
        .collect();
    out.sort_by_key(|s| s.package.as_str().len());
    out
}

/// What `list` knows about a package's names before `_golist`. The test driver
/// follows the chain's `pre_run`, read the way `get` reads it; a chain whose
/// `test` state does not parse leaves it unknown, so `get` reports that error
/// rather than `list`. The entrypoint families list only when the chain parses
/// and no runner applies to the package's tests: neither the chain's nor the
/// plugin's (`provider_runner`), which `apply_runner` would put on them.
fn list_context(
    kind: &GoPackageKind,
    states: &[State],
    pkg: &str,
    provider_runner: bool,
) -> listed::ListContext {
    let test_env = pick_test_env(states, pkg).ok();
    listed::ListContext {
        stdlib: matches!(kind, GoPackageKind::Stdlib { .. }),
        test_driver: test_env
            .as_ref()
            .map(|env| listed::test_driver(!env.pre_run.is_empty())),
        entrypoint_families: !provider_runner && test_env.is_some_and(|env| env.runner.is_none()),
    }
}

/// The `test = {...}` settings of a package's run targets: its own, over those
/// of its ancestors with `recursive = True`. `test` as a bool sets none.
fn pick_test_env(states: &[State], addr_pkg: &str) -> anyhow::Result<target_test::TestEnv> {
    let mut out = target_test::TestEnv::default();
    for state in applicable_states(states, addr_pkg, "test") {
        let Some(value @ Value::Map(_)) = state.state.get("test") else {
            continue;
        };
        let written = TestState::from_spec_value(value).map_err(|e| {
            let at = state_option(state, "test");
            // `test = {"skip": True}` is the likely mistake.
            if downcast_chain_ref::<UnknownOptions>(&e).is_some() {
                e.context(format!("{at} (to disable tests, use `test = False`)"))
            } else {
                e.context(at)
            }
        })?;
        out.env.extend(as_written(written.env));
        out.runtime_env.extend(as_written(written.runtime_env));
        out.pass_env.extend(written.pass_env);
        out.runtime_pass_env.extend(written.runtime_pass_env);
        out.pre_run
            .extend(written.pre_run.iter().map(|line| line.raw().to_string()));
        // An empty or null runner is not set, so it leaves an ancestor's.
        if let Some(runner) = written.runner.filter(|r| !r.is_empty()) {
            out.runner = Some(runner);
        }
        if let Some(deeper) = written.resources {
            // Per pool, deeper wins: a deeper map lays its pools over the
            // shallower ones. Anything but two maps is the deeper value as
            // written, so a bad shape still reaches `check_test_resources`.
            out.resources = match (out.resources.take(), deeper) {
                (Some(Value::Map(mut acc)), Value::Map(deeper)) => {
                    acc.extend(deeper);
                    Some(Value::Map(acc))
                }
                (_, deeper) => Some(deeper),
            };
        }
    }
    Ok(out)
}

/// Where an option of a state is written, for an error about it.
pub(crate) fn state_option(state: &State, key: &str) -> String {
    format!(
        "`{key}` in the go provider_state of //{}",
        state.package.as_str()
    )
}

/// Check the run target's merged `test.resources` with the SDK's parser, so a
/// bad declaration fails at `get`, with the run target's name. Exec's `parse`
/// would not say that a go `provider_state` wrote it.
fn check_test_resources(test_env: &target_test::TestEnv, addr: &Addr) -> anyhow::Result<()> {
    if let Some(v) = &test_env.resources {
        hplugin::driver::Resources::from_value(v).with_context(|| {
            format!(
                "{}: go provider_state `test.resources` does not parse",
                addr.format()
            )
        })?;
    }
    Ok(())
}

/// `string | list[string]`: what `parse_strings` takes (a bare string is a
/// one-element list), which is what the spec decoding of a `Vec<String>` takes.
fn strs() -> ParamType {
    Vec::<String>::spec_param_type()
}

/// `link`, as one state writes it. `go.link` resolves the references in `flags`.
#[derive(SpecStruct)]
struct LinkState {
    flags: Vec<Deferred<String>>,
    /// Addresses, or a `{group: addr | [addr, …]}` map naming dep groups.
    deps: HashMap<String, Vec<String>>,
    /// A field so that it is refused with its rewrite, not as an unknown key.
    #[spec(parse = refuse_runtime_deps, ty = HashMap::<String, Vec<String>>::spec_param_type())]
    #[expect(dead_code, reason = "only its key and its type are used")]
    runtime_deps: (),
}

fn refuse_runtime_deps(_: &Value) -> anyhow::Result<()> {
    anyhow::bail!(
        "`link.runtime_deps` is not supported: it never put anything beside the binary at run \
         time. To stamp a value another target produces without keying the link on it, read it \
         in a flag: `flags = [\"-X\", \"main.version=${{runtime_read://pkg:version}}\"]`"
    )
}

/// Collect the link settings (`flags`, `deps`) from the `link = {...}`
/// provider_states that apply to the binary's package: its own, and those of
/// `recursive` ancestors. They accumulate (shallow->deep), so a recursive
/// ancestor's flags/deps combine with the package's own.
///
/// Flags are kept as written: each entry is one linker argument. Two things are
/// refused, with an error that says what to write instead: a `deps` group named
/// like one of the plugin's own ([`driver_link::check_link_group`]), and
/// `runtime_deps`, which would put nothing beside the binary at run time.
fn pick_link(states: &[State], addr_pkg: &str) -> anyhow::Result<target_bin::LinkConfig> {
    let mut out = target_bin::LinkConfig::default();
    for state in applicable_states(states, addr_pkg, "link") {
        let Some(value) = state.state.get("link") else {
            continue;
        };
        let written =
            LinkState::from_spec_value(value).with_context(|| state_option(state, "link"))?;
        out.flags
            .extend(written.flags.iter().map(|flag| flag.raw().to_string()));
        for (group, addrs) in written.deps {
            out.deps.entry(group).or_default().extend(addrs);
        }
    }
    for group in out.deps.keys().filter(|g| !g.is_empty()) {
        driver_link::check_link_group(group)?;
    }
    Ok(out)
}

/// The closest (deepest) ancestor state carrying `key`, with that entry's value.
///
/// Used for the `go_codegen_deps` / `go_embed_deps` lookups, which do not need
/// `go_codegen_root`. A BUILD file that declares only `go_codegen_deps` still
/// adds those deps to descendant `_golist` targets, so that generated `.go`
/// files reach the sandbox.
fn deepest_state_with<'a>(states: &'a [State], key: &str) -> Option<(&'a State, &'a Value)> {
    states
        .iter()
        .filter_map(|s| s.state.get(key).map(|v| (s, v)))
        .max_by_key(|(s, _)| s.package.as_str().len())
}

/// Query-language pattern selecting exactly the package `pkg` (`//` for root).
fn pkg_pattern(pkg: &str) -> String {
    format!("//{pkg}")
}

/// Default query scope for a package's source/embed lanes, when no codegen root is
/// declared: the package's **subtree**. It includes a generator in a sub-package
/// of the Go package that uses its output (`app/openapi` bundles a spec that `app`
/// embeds). The query also has `tree_output(pkg)`, so a target whose output lands
/// elsewhere never matches.
///
/// The **root** package is the exception, and its scope is that package alone. Its
/// subtree is the entire workspace, with the provider namespaces (`//@heph/…`)
/// that are not source packages. Resolving every target in the repo to a def for
/// this query is slow, and wrong when some names belong to other providers. A
/// root-level Go package whose generator is in a sub-package must declare a
/// codegen root.
fn default_scope(pkg: &str) -> String {
    if pkg.is_empty() {
        pkg_pattern(pkg)
    } else {
        pkg_prefix_pattern(pkg)
    }
}

/// Query-language pattern selecting every package under `pkg` (`//...` for root).
fn pkg_prefix_pattern(pkg: &str) -> String {
    if pkg.is_empty() {
        "//...".to_string()
    } else {
        format!("//{pkg}/...")
    }
}

/// The `@heph/query` addr selecting `go_test_data`-labelled targets in `pkg`.
///
/// Excludes the `go` provider: targets from BUILD files carry this label, never
/// go targets. There is one go target per variant, and resolving the spec of
/// each would build the whole golist/std graph of its variant.
fn go_test_data_query_addr(pkg: &str) -> Addr {
    let expr = format!("{} && label(go_test_data)", pkg_pattern(pkg));
    hplugin_query::pluginquery::query_addr(&expr, "", &["go"])
}

/// The fs-glob pattern for every file in package `pkg`'s tree (`**/*` for root).
fn pkg_tree_glob(pkg: &str) -> String {
    if pkg.is_empty() {
        "**/*".to_string()
    } else {
        format!("{}/**/*", pluginfs::escape_fs_literal(pkg))
    }
}

/// Source addrs the package sandbox needs beyond the canonical `*.go` filesystem
/// glob. Includes:
/// 1. `**/*` filesystem glob (excluding `.go` files): the checked-in non-Go
///    sources (e.g. embedded files).
/// 2. `query("… && label(go_src) && tree_output(pkg)")`: the full output tree
///    of any codegen target labelled `go_src`, unpacked into the pkg dir. So both
///    generated `.go` files and the non-go outputs beside them (e.g. `.wasm.br`)
///    are in the sandbox.
/// 3. `go_codegen_deps` from the closest ancestor BUILD state: codegen targets
///    named explicitly, which need no `go_src` label.
///
/// `_golist` stages them so that `go list` can resolve `//go:embed` patterns
/// into `EmbedFiles`.
fn compute_pkg_src_addrs(pkg_str: &str, states: &[State]) -> anyhow::Result<Vec<String>> {
    // Exclude `.go` files, which have their own lane, and `go.mod`/`go.sum`,
    // which `_golist` gets from the modfiles (`_go_mod`) lane as `fs:file` deps.
    // If this glob had them too, two targets would write the same file in the
    // sandbox, which the sandbox runner rejects as an output collision.
    let non_go_glob_addr = pluginfs::glob_addr(
        &pkg_tree_glob(pkg_str),
        &["**/*.go", "**/go.mod", "**/go.sum"],
    );
    let mut addrs = vec![non_go_glob_addr.format()];
    addrs.extend(labelled_src_lane(
        pkg_str,
        states,
        "go_src",
        "go_codegen_deps",
    )?);
    Ok(addrs)
}

/// One labelled source lane of package `pkg_str`: the query for targets
/// labelled `label` whose output lands in the package's tree, then the explicit
/// deps under `deps_key` from the closest ancestor BUILD state (targets that
/// don't carry the label). The `go_src` lane (`_golist`) and the
/// `go_embed_src` lane (embeds only) both use it, and so have the same scope.
fn labelled_src_lane(
    pkg_str: &str,
    states: &[State],
    label: &str,
    deps_key: &str,
) -> anyhow::Result<Vec<String>> {
    // Scope: every package under the codegen root if one is declared, else the
    // target's own package *and everything under it*.
    //
    // The own package alone is not enough. A generator is often in a sub-package
    // of the Go package that uses its output: `app/openapi` bundles a spec into
    // `app/openapi/openapi_gen.yaml`, which `app` embeds. A `//pkg` scope would
    // reject that generator, and the fs glob skips the files that heph knows are
    // generated. The embed would then resolve on some runs only, and fail with
    // "//go:embed pattern(s) matched no files" on others.
    //
    // The wider scope adds no other target: `tree_output(pkg)` still requires the
    // output to land in *this* package's tree.
    let scope = match pick_codegen_root(states) {
        Some(root) => pkg_prefix_pattern(root.package.as_str()),
        None => default_scope(pkg_str),
    };
    // The terms go from cheap to expensive, because the engine evaluates `&&`
    // from left to right and stops at the first term that fails. `scope` needs
    // only the addr and no IO, `label` needs the spec (`get_spec`), and
    // `tree_output` needs the def (`get_def`, the most expensive).
    //
    // Exclude the `go` provider: only codegen targets from BUILD files carry the
    // `go_src`/`go_embed_src` labels, never go targets. Without this the query
    // would resolve, and build deps of, the go targets of every variant.
    let expr = format!("{scope} && label({label}) && tree_output({pkg_str})");
    let query_addr = hplugin_query::pluginquery::query_addr(&expr, "", &["go"]);
    let mut addrs = vec![query_addr.format()];

    if let Some((_, deps_val)) = deepest_state_with(states, deps_key) {
        let deps = parse_strings(deps_val)
            .with_context(|| format!("parsing {deps_key} from go provider_state"))?;
        addrs.extend(deps);
    }
    Ok(addrs)
}

#[cfg(test)]
pub(crate) use toolchain::toolchain_tool_addr;

/// The probe a consumer reads its launcher GOROOT from: for its
/// effective toolchain (`gotool`) and its effective `runner` (the raw spec
/// value; absent, empty or `local` is none), resolved against the consumer's
/// `pkg`. `None` in pinned mode: the SDK is a tree and has no probe.
pub(crate) fn toolchain_probe_addr(
    gotool: &str,
    runner: Option<&str>,
    pkg: &PkgBuf,
) -> anyhow::Result<Option<Addr>> {
    let runner = match runner {
        None | Some("" | toolchain_probe::PROBE_LOCAL_RUNNER) => None,
        Some(raw) => Some(
            hplugin::driver::TargetAddr::parse(raw, pkg)
                .with_context(|| format!("go provider: runner {raw:?}"))?
                .r#ref,
        ),
    };
    toolchain_probe::own_probe_addr(gotool, runner.as_ref())
}

/// The drivers that stage the toolchain as the tool `go` and read a launcher's
/// GOROOT from its probe.
pub(crate) const PROBE_CONSUMER_DRIVERS: &[&str] = &[
    listed::DRIVER_GOLIST,
    listed::DRIVER_COMPILE,
    listed::DRIVER_LINK,
    thirdparty::DRIVER_DOWNLOAD,
    // The standard library's facts list std with the toolchain's `go`.
    crate::plugingo::driver_lint_std_facts::DRIVER_LINT_STD_FACTS,
    // An analyze target stages a toolchain (its `gotool`) only when its
    // config enables a linter that reads GOROOT or go.mod.
    "go.lint",
];

/// Point a managed Go spec at its toolchain's probe:
/// `toolchain_probe = "${runtime_read://<probe>}"`. The probe is named for the
/// spec's own `go_version` and its **effective** runner, so this must run after
/// [`ProviderInner::apply_runner`]. That runner is the spec's `runner` field,
/// which holds the more specific one or the plugin's. A spec without the field
/// has no runner: the driver's default is the same plugin option, and
/// `apply_runner` writes that option when it is set. Pinned mode writes nothing.
///
/// The reference names the runner's address, but no def hash takes it: a
/// consumer hashes only whether it reads a probe. All generated specs pass
/// through here, so a new kind of target cannot miss it.
fn apply_toolchain_probe(spec: &mut hplugin::provider::TargetSpec) -> anyhow::Result<()> {
    if !PROBE_CONSUMER_DRIVERS.contains(&spec.driver.as_str()) {
        return Ok(());
    }
    // `go.lint`'s `go_version` is the language version; its toolchain
    // selector is `gotool`.
    let field = if spec.driver == "go.lint" {
        "gotool"
    } else {
        "go_version"
    };
    let gotool = match spec.config.get(field) {
        // An analyze target whose config enables no linter that reads GOROOT or
        // go.mod stages no toolchain.
        None if spec.driver == "go.lint" => return Ok(()),
        Some(Value::String(v)) => v.as_str(),
        other => anyhow::bail!(
            "go provider: {} spec {} has no string `{field}` ({other:?})",
            spec.driver,
            spec.addr.format()
        ),
    };
    let runner = match spec.config.get("runner") {
        None => None,
        Some(Value::String(r)) => Some(r.as_str()),
        Some(other) => anyhow::bail!(
            "go provider: {} spec {} has a non-string `runner` ({other:?})",
            spec.driver,
            spec.addr.format()
        ),
    };
    let Some(probe) = toolchain_probe_addr(gotool, runner, &spec.addr.package)
        .with_context(|| format!("naming the toolchain probe of {}", spec.addr.format()))?
    else {
        return Ok(());
    };
    spec.config.insert(
        "toolchain_probe".to_string(),
        Value::String(format!(
            "${{{}:{}}}",
            hcore::template::RUNTIME_READ_KIND,
            probe.format()
        )),
    );
    Ok(())
}

/// Address set for the `go_embed_src` lane: targets whose outputs are consumed
/// *only* via `//go:embed`, never parsed by `go list`.
///
/// They are **not in `_golist`** (unlike [`compute_pkg_src_addrs`]), so a slow
/// asset build, e.g. a frontend bundle, never blocks list/query/metadata or
/// `go list` itself. `go list` still reports the patterns, which it reads from
/// the `.go` source. The compile stages these files and resolves the patterns
/// against them. Sources:
/// 1. `query("… && label(go_embed_src) && tree_output(pkg)")`: codegen targets
///    labelled `go_embed_src`.
/// 2. `go_embed_deps` from the closest ancestor BUILD state: embed targets named
///    explicitly, which need no label.
fn compute_embed_src_addrs(pkg_str: &str, states: &[State]) -> anyhow::Result<Vec<String>> {
    labelled_src_lane(pkg_str, states, "go_embed_src", "go_embed_deps")
}

/// The package's static (checked-in) non-Go source tree as a single fs-glob addr,
/// excluding `.go`. The compile stages it in its `embed_src` group when a package
/// embeds but `go list` reports no `EmbedFiles`.
///
/// `go list` resolves the embeds of a package all or nothing. A `go_embed_src`
/// file is not in `_golist`, so its pattern does not resolve there, and
/// `EmbedFiles` is then empty for the checked-in files too. With the static tree
/// staged, the driver's own selector, which follows Go's rules, finds those files.
/// The glob skips files that heph generated, so no `go_embed_src` output is staged
/// twice.
fn pkg_static_embed_glob_addr(pkg_str: &str) -> String {
    pluginfs::glob_addr(&pkg_tree_glob(pkg_str), &["**/*.go"]).format()
}

impl ProviderInner {
    async fn handle_get(self: Arc<Self>, req: GetRequest) -> Result<GetResponse, GetError> {
        let addr = &req.addr;

        // `//@heph/go/toolchain/host:go`: `gotool = "host"` as a target. It comes
        // before the pinned versions, because `host` is not a version.
        if addr.name == toolchain::TOOLCHAIN_NAME
            && toolchain::version_from_pkg(addr.package.as_str())
                == Some(toolchain::ToolchainPkg::Host)
        {
            // One host toolchain per runner, and the runner comes from the
            // plugin: an arg would name a second target with the same spec.
            if !addr.args.is_empty() {
                return Err(GetError::Other(anyhow::anyhow!(
                    "{} takes no args: the host Go toolchain is {}",
                    addr.format(),
                    toolchain::host_toolchain_addr().format()
                )));
            }
            let spec = host_toolchain::build_spec(addr.clone(), &current_goos(), &current_goarch());
            return Ok(GetResponse::new(spec));
        }

        // A launcher toolchain's GOROOT probe, matched before a package is
        // decoded: there is no such directory.
        if toolchain_probe::is_probe(addr) {
            let spec = toolchain_probe::build_spec(addr).map_err(GetError::Other)?;
            return Ok(GetResponse::new(spec));
        }

        // Hermetic Go toolchain: `//@heph/go/toolchain/<version>:go` downloads
        // the pinned SDK for the host platform.
        if addr.name == toolchain::TOOLCHAIN_NAME
            && let Some(toolchain::ToolchainPkg::Pinned(version)) =
                toolchain::version_from_pkg(addr.package.as_str())
        {
            let (goos, goarch) = (current_goos(), current_goarch());
            let key = toolchain::checksum_key(version, &goos, &goarch);
            // The checksum is optional. Without one, the toolchain target gets an
            // empty sha256: its driver warns, and does not verify the download.
            let sha256 = self
                .sdk_checksums
                .get(&key)
                .map(String::as_str)
                .unwrap_or("");
            let spec = toolchain::build_spec(addr.clone(), version, &goos, &goarch, sha256);
            return Ok(GetResponse::new(spec));
        }

        // The shared Go build cache: `//@heph/go/gocache:cache@<factors>` is a
        // `scratch` declaration, not a buildable target. Like the toolchain above,
        // it is matched before a package is decoded: there is no such directory.
        if gocache::is_gocache_pkg(addr.package.as_str()) {
            if addr.name == gocache::GOCACHE_NAME {
                return Ok(GetResponse {
                    meta: None,
                    target_spec: gocache::build_spec(addr.clone()),
                });
            }
            if addr.name == gocache::GOMODCACHE_NAME {
                return Ok(GetResponse {
                    meta: None,
                    target_spec: gocache::build_modcache_spec(addr.clone()),
                });
            }
        }

        // Standard library install: `@heph/go/std:install` builds all of std from
        // source, once per variant. Each package's `build_lib` extracts its archive
        // from that output. The bare `@heph/go/std` package does not decode as a
        // Stdlib import path, so it is handled before a package is decoded. Std is
        // compiled with the variant's factors, so the variant is resolved here.
        if addr.package.as_str() == target_std::STD_PKG && addr.name == "install" {
            // std:install is always internal (it carries `vp`), so `module_root`
            // is unused. std belongs to no user module. Its `vp`, the package that
            // declares the consumer's variant, always applies, so that std builds
            // with the consumer's factors.
            let (factors, _vref) =
                variant::resolve(addr, &req.states, "", req.executor.as_ref(), true)
                    .await
                    .map_err(GetError::Other)?;
            let spec =
                target_std::install_spec(addr.clone(), &factors, &self.go_version, &self.cctool)
                    .map_err(GetError::Other)?;
            return Ok(GetResponse::new(spec));
        }

        // The standard library's facts, one target per variant beside
        // `install` (see `driver_lint_std_facts`). None under race, as no lint
        // target is (see [`is_lint_unit_name`]).
        if crate::plugingo::driver_lint_std_facts::is_std_facts_addr(addr) {
            let (factors, _vref) =
                variant::resolve(addr, &req.states, "", req.executor.as_ref(), true)
                    .await
                    .map_err(GetError::Other)?;
            if factors.race {
                return Err(GetError::NotFound);
            }
            let govet_addr = self.govet_tool_addr().map_err(GetError::Other)?;
            return Ok(GetResponse::new(
                crate::plugingo::driver_lint_std_facts::build_spec(
                    addr.clone(),
                    &factors,
                    &self.go_version,
                    &govet_addr,
                ),
            ));
        }

        let kind = match self.pkgs.decode(&addr.package) {
            Some(k) => k,
            None => return Err(GetError::NotFound),
        };

        // A first-party package inside a subtree that the plugin's own `skip`
        // names does not resolve. The package walk (`collect_go_packages`) prunes
        // the same subtree.
        let pkg_path = Path::new(addr.package.as_str());
        let first_party = matches!(&*kind, GoPackageKind::FirstParty { .. });
        if first_party
            && self
                .own_skip
                .try_prunes_package(&self.workspace_root, pkg_path)
                .map_err(GetError::Other)?
        {
            return Err(GetError::NotFound);
        }

        // Reject names this provider doesn't own before any `go list`. For a
        // foreign name (e.g. a buildfile codegen target sharing a Go package dir),
        // `go list` and its `label(go_src)` query would be wasted work and cause a
        // cycle. See `Config::foreign_name_guard` for why it can be turned off.
        if self.foreign_name_guard && !is_known_go_target_name(&addr.name) {
            return Err(GetError::NotFound);
        }

        // In a folder that only the workspace's `fs.skip` names, what an importer
        // outside needs still resolves. The rest is not found and not an error:
        // on an error, `heph tool gc` would keep the cache entries of a folder
        // that was added to `fs.skip` after they were written.
        if first_party
            && !IMPORTED_TARGET_NAMES.contains(&addr.name.as_str())
            && self
                .skip
                .try_prunes_package(&self.workspace_root, pkg_path)
                .map_err(GetError::Other)?
        {
            tracing::debug!(
                addr = %addr.format(),
                "go package in a folder that `fs.skip` names: only what an import of it needs \
                 resolves: not found",
            );
            return Err(GetError::NotFound);
        }

        // `_go_mod` copies go.mod/go.sum. It has no variant (its addr carries no
        // `v`), so it is handled before variant resolution.
        if addr.name == "_go_mod" {
            let module_root = self.workspace_root.join(addr.package.as_str());
            let mod_files: Vec<String> = ["go.mod", "go.sum"]
                .iter()
                .filter(|f| module_root.join(f).exists())
                .map(|f| f.to_string())
                .collect();
            if mod_files.is_empty() {
                return Err(GetError::NotFound);
            }
            let spec = target_modfiles::build_spec(addr.clone(), &mod_files);
            return Ok(GetResponse::new(spec));
        }

        // `download` runs `go mod download` and outputs the module's source tree,
        // so its consumers read sandboxed sources and not the host's GOMODCACHE.
        // It exists at the module root only. A module's bytes do not depend on the
        // variant (its addr carries no `v`), so it is handled before variant
        // resolution.
        if addr.name == "download" {
            if let GoPackageKind::ThirdParty {
                module,
                version,
                subpath,
                ..
            } = &*kind
            {
                if !subpath.is_empty() {
                    return Err(GetError::NotFound);
                }
                let spec = thirdparty::build_download_spec(
                    addr.clone(),
                    module,
                    version,
                    &self.go_version,
                );
                return Ok(GetResponse::new(spec));
            }
            return Err(GetError::NotFound);
        }

        // The same check as `foreign_name_guard` above, for when that one is off. A
        // name this provider doesn't own must be not found, so that the engine asks
        // the next provider. Variant resolution, below, would return an error.
        if !is_known_go_target_name(&addr.name) {
            return Err(GetError::NotFound);
        }

        // The workspace-relative go.mod dir. The search for a bare `@v` among the
        // package's ancestors stops there, not at the repo root. It also selects
        // the module's shared `GOCACHE`.
        let module_rel = module_root_rel(&kind, &self.workspace_root);

        // `format` / `format-check` have no variant (see
        // `VARIANT_FREE_TARGET_NAMES`), so they are handled before variant
        // resolution.
        if VARIANT_FREE_TARGET_NAMES.contains(&addr.name.as_str()) {
            return match self.get_format(addr, &kind).map_err(GetError::Other)? {
                Some(resp) => Ok(resp),
                None => Err(GetError::NotFound),
            };
        }

        // `lint-check` / `lint` have one bare addr per package, which combines the
        // `_lint-analyze` units of every ancestry variant (see
        // `VARIANT_AGGREGATE_TARGET_NAMES`). So they too are handled before variant
        // resolution. `lint-inspect` reads the same reports and resolves the same
        // way. It is never listed: a failing `lint-check` prints its address.
        if VARIANT_AGGREGATE_TARGET_NAMES.contains(&addr.name.as_str())
            || addr.name == LINT_INSPECT_TARGET
        {
            // provider_state(provider="go", lint=False) opts the package out of the
            // user-facing lint targets. Check it first, so that a skipped package
            // never runs a `go list` per ancestry variant.
            if pick_lint_skip(&req.states, addr.package.as_str()) {
                return Err(GetError::NotFound);
            }
            return Arc::clone(&self)
                .get_lint_aggregate(&req, &kind, &module_rel)
                .await;
        }

        // test_gen picks its own variant, and a package without `gen` declines
        // here, before any `go list`.
        if addr.name == TEST_GEN || addr.name == XTEST_BINARY_TARGET {
            return self.get_test_gen(&req, &kind, &module_rel).await;
        }

        // Host-default `build`: `//pkg:build` with no addr args at all is a `group`
        // that forwards to `build@v=<variant>`, for the first ancestry variant
        // matching this machine's goos/goarch. Only first-party packages have a
        // `build`, so only they have this one.
        //
        // The check is `args.is_empty()`, NOT "no `v`". An older BUILD file can hold
        // `build@goos=linux,goarch=amd64`. That names another platform, so it must
        // not build the host variant.
        if addr.name == "build"
            && addr.args.is_empty()
            && matches!(&*kind, GoPackageKind::FirstParty { .. })
        {
            let chosen = variant::ancestry_variants_with_factors(&req.states, &module_rel)
                .into_iter()
                .find(|(_, f)| f.is_host());
            let Some((vref, _)) = chosen else {
                return Err(GetError::NotFound);
            };
            // This target must resolve exactly where the real `build` does: in a
            // `main` package. Elsewhere this addr itself must be not found. The
            // codegen, query and `validate` walks skip a target whose own addr is
            // not found, but they report a `group` whose `build@v=…` dep is not
            // found. The answer comes from the chosen variant's `_golist`, which the
            // engine caches and the real `build@v=…` reads too.
            let golist_addr = self.make_addr_with_name(&addr.package, "_golist", &vref);
            match self
                .read_golist_package(Arc::clone(&req.executor), &golist_addr)
                .await
            {
                Ok(pkg) if pkg.name.as_deref() == Some("main") => {}
                Ok(_) => return Err(GetError::NotFound),
                Err(e) if downcast_chain_ref::<NoGoFilesError>(&e).is_some() => {
                    return Err(GetError::NotFound);
                }
                Err(e) => return Err(GetError::Other(e)),
            }
            let target = Addr::new(
                addr.package.clone(),
                "build".to_string(),
                BTreeMap::from([("v".to_string(), vref.name.clone())]),
            );
            return Ok(GetResponse {
                meta: None,
                target_spec: magic_build_group_spec(addr.clone(), &target),
            });
        }

        // A go target that takes a variant accepts only these addr args:
        //   - `v`: the variant, alone on an entry target.
        //   - `vp`: the package that defines the variant, on a library or a dep.
        //   - `race`: a race-detector build, from a `*_race` entry target down.
        //   - `debug`: the debug tree, from a `*_debug` entrypoint down.
        //   - on an entrypoint family, its params (`test`, and `port` on a debug
        //     family), which the engine checks and substitutes after `get`.
        //
        // Any other arg names no target, so it is not found, and not an error.
        // Older caches hold entries whose addr has `goos`/`goarch`, and `heph tool
        // gc` removes an entry only when its addr is not found. On an error it
        // would keep the entry forever.
        let family_params =
            target_attached::family(&addr.name).map_or(&[][..], |(_, use_case)| use_case.params());
        if let Some(bad) = addr.args.keys().find(|k| {
            !(matches!(
                k.as_str(),
                "v" | "vp" | factors::RACE_ARG | factors::DEBUG_ARG
            ) || family_params.contains(&k.as_str()))
        }) {
            tracing::debug!(
                addr = %addr.format(),
                arg = %bad,
                "go target rejects addr arg (allowed: v, vp, race, debug; select a build \
                 variant with `@v=NAME`): not found",
            );
            return Err(GetError::NotFound);
        }

        // Whether the addr's `vp` applies:
        //   - std / thirdparty: always. They belong to no user module and declare
        //     no variant, so they build with the consumer's factors, which only
        //     `vp` gives. Without it they would find no variant and fail.
        //   - first-party: only when it names a package in *this* target's own go
        //     module. A consumer in another module passes a `vp` of its own module,
        //     and the variants declared there must not apply here.
        let vp_same_module = match &*kind {
            GoPackageKind::Stdlib { .. } | GoPackageKind::ThirdParty { .. } => true,
            GoPackageKind::FirstParty { .. } => addr
                .args
                .get("vp")
                .is_some_and(|vp| pkg_in_module(vp, &module_rel, &self.pkgs)),
        };
        // A bare `@v` (entry target) resolves among the package and its ancestors
        // in the module. `@v,vp` (library / dependency target) resolves among all
        // the variants of the module. `factors` is what this target builds with,
        // and `vref` goes onto the address of every sub-target and dependency.
        let (factors, vref) = variant::resolve(
            addr,
            &req.states,
            &module_rel,
            req.executor.as_ref(),
            vp_same_module,
        )
        .await
        .map_err(GetError::Other)?;

        // `test_race`/`xtest_race` are `test`/`xtest` with the race factor on. The
        // factor must be set here, before anything makes a dependency address:
        // every internal addr is built from `vref`, so all of them get `race=1`.
        // The `match` that builds the spec, below, uses `dispatch_name`. The spec
        // keeps the address the user asked for.
        let (dispatch_name, factors, vref) = match race_entry_base(&addr.name) {
            Some(base) => {
                let mut f = factors;
                f.race = true;
                (base, f, vref.with_race(true))
            }
            None => (addr.name.as_str(), factors, vref),
        };

        // A race build has no lint (see [`is_lint_unit_name`]). `lint-check` and
        // `lint` take no addr args, so `race=1` already names none of them.
        if factors.race && is_lint_unit_name(&addr.name) {
            return Err(GetError::NotFound);
        }

        // The spec of `_golist` needs no `go list`. It is handled before the stdlib
        // check because stdlib packages have one too, which caches their deps.
        if addr.name == "_golist" {
            return self
                .get_golist_spec(addr.clone(), &kind, &factors, &req.states)
                .map_err(GetError::Other);
        }

        // The other stdlib targets need no `go list`.
        if let GoPackageKind::Stdlib { import_path } = &*kind {
            return self.get_stdlib(addr.clone(), import_path, &factors, &vref);
        }

        // provider_state(provider="go", test=False) opts the package out of its
        // test targets, and its descendants too with `recursive = True`. Check it
        // before the `_golist` resolve below, so that a skipped package never runs
        // `go list` for them.
        if is_test_target_name(&addr.name) && pick_test_skip(&req.states, addr.package.as_str()) {
            return Err(GetError::NotFound);
        }

        let import_path = match &*kind {
            GoPackageKind::FirstParty { import_path, .. } => import_path.clone(),
            GoPackageKind::ThirdParty {
                module, subpath, ..
            } => {
                if subpath.is_empty() {
                    module.clone()
                } else {
                    format!("{}/{}", module, subpath)
                }
            }
            GoPackageKind::Stdlib { .. } => return Err(GetError::NotFound),
        };

        // Resolve package info via the `_golist` target (cached by the engine).
        // `read_golist_package` returns `NoGoFilesError` when `go list -e` reports
        // that the package has no buildable Go files. No target exists then.
        // The debug tree reads the ordinary tree's listing (`VariantRef::listing`).
        let golist_addr = self.make_addr_with_name(&addr.package, "_golist", &vref.listing());
        let pkg = match self
            .read_golist_package(Arc::clone(&req.executor), &golist_addr)
            .await
        {
            Ok(p) => p,
            Err(e) if downcast_chain_ref::<NoGoFilesError>(&e).is_some() => {
                return Err(GetError::NotFound);
            }
            Err(e) => return Err(GetError::Other(e)),
        };

        if pkg.dir.is_none() {
            return Err(GetError::Other(anyhow::anyhow!(
                "package '{}' has no Dir",
                import_path
            )));
        }

        // The module root drives which directory `go list` runs from for transitive deps.
        let module_root = match &*kind {
            GoPackageKind::FirstParty { module_root, .. } => module_root.clone(),
            GoPackageKind::ThirdParty { module_root, .. } => module_root.clone(),
            GoPackageKind::Stdlib { .. } => return Err(GetError::NotFound),
        };

        match dispatch_name {
            "build_lib" => {
                // A package with test files only has no library. `go list` reports
                // no error for it, so the `NoGoFilesError` check above does not
                // cover it.
                if pkg.go_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let transitive = self
                    .collect_direct_libs(
                        Arc::clone(&req.executor),
                        &pkg.imports,
                        &[],
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;

                // The package embeds iff `go list` reported any embed pattern/file.
                // Only then does `go.compile` need the golist addr: it resolves the
                // embedcfg itself from `_golist`'s package.bin.
                let embedding = !pkg.embed_patterns.is_empty() || !pkg.embed_files.is_empty();
                let embed_golist = if embedding { Some(&golist_addr) } else { None };

                let pkg_addrs = self
                    .read_golist_package_addrs(Arc::clone(&req.executor), &golist_addr)
                    .await
                    .map_err(GetError::Other)?;
                let spec = match &*kind {
                    GoPackageKind::ThirdParty { .. } => thirdparty::build_lib_spec(
                        addr.clone(),
                        &pkg,
                        &factors,
                        &transitive.libs,
                        &pkg_addrs.go_files,
                        &pkg_addrs.s_files,
                        &pkg_addrs.h_files,
                        &pkg_addrs.extra_h_files,
                        embed_golist,
                        &pkg_addrs.embed_files,
                        &self.go_version,
                        &module_rel,
                    ),
                    _ => {
                        // `go_embed_src` assets (kept out of `_golist`) are staged
                        // for the compile, whose driver makes the embedcfg from them.
                        let mut embed_src_addrs = if embedding {
                            compute_embed_src_addrs(addr.package.as_str(), &req.states)
                                .map_err(GetError::Other)?
                        } else {
                            Vec::new()
                        };
                        // The package embeds, but `go list` resolved no EmbedFiles: a
                        // `go_embed_src` pattern made it drop the checked-in ones too
                        // (see `pkg_static_embed_glob_addr`).
                        if embedding && pkg_addrs.embed_files.is_empty() {
                            embed_src_addrs.push(pkg_static_embed_glob_addr(addr.package.as_str()));
                        }
                        target_lib::build_spec(
                            addr.clone(),
                            &import_path,
                            pkg.name.as_deref().unwrap_or(""),
                            &factors,
                            &transitive.libs,
                            &pkg_addrs.go_files,
                            &self.go_version,
                            &module_rel,
                            pkg.module.as_ref(),
                            embed_golist,
                            &pkg_addrs.embed_files,
                            &embed_src_addrs,
                        )
                    }
                };
                Ok(GetResponse::new(spec))
            }
            // The facts of a package nobody lints: a third-party package, or a
            // first-party one in a module with no golangci config (a linted
            // module's `_lint-analyze` carries its facts). The plain unit only:
            // importers compile against `build_lib`. The config is not an input.
            crate::plugingo::driver_lint_facts::LINT_FACTS_TARGET => {
                if pkg.go_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let (module_path, lang_version, run_go) = match &*kind {
                    GoPackageKind::FirstParty { module_path, .. } => {
                        if self.golangci_config_addr(&module_root).is_some() {
                            return Err(GetError::NotFound);
                        }
                        // As `_lint-analyze` would type-check it, were it linted.
                        let go_mod = self.load_go_mod(&module_root).map_err(GetError::Other)?;
                        let lang = go_mod.go_version.clone().unwrap_or_else(|| {
                            crate::plugingo::driver_compile::DEFAULT_GO_MOD_VERSION.to_string()
                        });
                        let run_go = self
                            .golangci_run_go(&module_root)
                            .map_err(GetError::Other)?;
                        (module_path.as_str(), lang, Some(run_go))
                    }
                    // golangci-lint type-checks a dependency at its module's
                    // `go` directive (go/packages' `Module.GoVersion`), and the
                    // inline analyzer records it as the callee's version. Without
                    // that directive both use the toolchain's own version.
                    GoPackageKind::ThirdParty { module, .. } => (
                        module.as_str(),
                        pkg.module
                            .as_ref()
                            .and_then(|m| m.go_version.clone())
                            .unwrap_or_default(),
                        None,
                    ),
                    GoPackageKind::Stdlib { .. } => return Err(GetError::NotFound),
                };
                let transitive = self
                    .collect_direct_libs(
                        Arc::clone(&req.executor),
                        &pkg.imports,
                        &[],
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;
                let facts_libs: Vec<(String, Addr)> = transitive
                    .libs
                    .iter()
                    .filter_map(|(ip, dep)| self.lint_facts_addr(dep).map(|a| (ip.clone(), a)))
                    .collect();
                let pkg_addrs = self
                    .read_golist_package_addrs(Arc::clone(&req.executor), &golist_addr)
                    .await
                    .map_err(GetError::Other)?;
                let govet_addr = self.govet_tool_addr().map_err(GetError::Other)?;
                let spec = crate::plugingo::driver_lint_facts::build_spec(
                    crate::plugingo::driver_lint_facts::LintFactsParams {
                        addr: addr.clone(),
                        import_path: &import_path,
                        module_path,
                        factors: &factors,
                        lang_version: &lang_version,
                        run_go: run_go.as_deref(),
                        libs: &transitive.libs,
                        facts_libs: &facts_libs,
                        sources: &pkg_addrs.go_files,
                        govet_addr: &govet_addr,
                    },
                );
                Ok(GetResponse::new(spec))
            }
            // Analyze unit: runs heph-govet, which writes `lint.facts` (read by
            // the units of its importers) and `lint-report.json` (read by
            // `lint-check` and `lint`).
            //
            // There is one analyze target per unit `go list -test` reports: the plain
            // package (`_lint-analyze`, whose facts its importers read), the
            // package with its in-package tests (`_lint-analyze-test`, `p [p.test]`)
            // and the external test package (`_lint-analyze-xtest`, `p_test`).
            //
            // Each type-checks against the archives its test build compiles with,
            // as `build_test_lib` and `build_xtest_lib` do. The xtest cycle is the
            // one exception: `build_xtest_lib` keeps P's plain lib there, and lint
            // uses P's test variant, as `go vet` does (`lint_xtest_p_lib_name`).
            name @ (crate::plugingo::driver_lint::ANALYZE_TARGET
            | crate::plugingo::driver_lint::ANALYZE_TEST_TARGET
            | crate::plugingo::driver_lint::ANALYZE_XTEST_TARGET) => {
                use crate::plugingo::driver_lint::LintVariant;
                let Some(variant) = LintVariant::from_analyze_target_name(name) else {
                    return Err(GetError::NotFound);
                };
                // A unit with no files of its own does not exist: `go list -test`
                // reports `p [p.test]` only for a package with in-package tests,
                // and `p_test` only with external ones.
                let (own_files, imports, extra_imports): (&[String], &[String], &[String]) =
                    match variant {
                        LintVariant::Plain => (&pkg.go_files, &pkg.imports, &[]),
                        LintVariant::Test => (&pkg.test_go_files, &pkg.imports, &pkg.test_imports),
                        LintVariant::Xtest => (&pkg.xtest_go_files, &pkg.xtest_imports, &[]),
                    };
                if own_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let transitive = self
                    .collect_direct_libs(
                        Arc::clone(&req.executor),
                        imports,
                        extra_imports,
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;
                // The external test package sees P's test variant, as `go vet`
                // does (see `lint_xtest_p_lib_name`).
                let libs: std::borrow::Cow<'_, [(String, Addr)]> = match variant {
                    LintVariant::Xtest => {
                        let p_lib_name = lint_xtest_p_lib_name(&pkg);
                        std::borrow::Cow::Owned(
                            transitive
                                .libs
                                .iter()
                                .filter_map(|(ip, a)| {
                                    if *ip != import_path {
                                        return Some((ip.clone(), a.clone()));
                                    }
                                    p_lib_name.map(|name| {
                                        (
                                            ip.clone(),
                                            self.make_addr_with_name(&addr.package, name, &vref),
                                        )
                                    })
                                })
                                .collect(),
                        )
                    }
                    LintVariant::Plain | LintVariant::Test => {
                        std::borrow::Cow::Borrowed(transitive.libs.as_slice())
                    }
                };

                // One facts dep per direct lib: see `lint_facts_addr`.
                let facts_libs: Vec<(String, Addr)> = libs
                    .iter()
                    .filter_map(|(ip, dep)| self.lint_facts_addr(dep).map(|a| (ip.clone(), a)))
                    .collect();

                let pkg_addrs = self
                    .read_golist_package_addrs(Arc::clone(&req.executor), &golist_addr)
                    .await
                    .map_err(GetError::Other)?;
                // The unit's sources, as `go list -test` compiles them.
                let src_addrs: std::borrow::Cow<'_, [String]> = match variant {
                    LintVariant::Plain => std::borrow::Cow::Borrowed(&pkg_addrs.go_files),
                    LintVariant::Test => std::borrow::Cow::Owned(
                        pkg_addrs
                            .go_files
                            .iter()
                            .chain(&pkg_addrs.test_go_files)
                            .cloned()
                            .collect(),
                    ),
                    LintVariant::Xtest => std::borrow::Cow::Borrowed(&pkg_addrs.xtest_go_files),
                };
                // The external test package's import path, as `build_xtest_lib`'s.
                let unit_import_path: std::borrow::Cow<'_, str> = match variant {
                    LintVariant::Xtest => std::borrow::Cow::Owned(format!("{import_path}_test")),
                    LintVariant::Plain | LintVariant::Test => {
                        std::borrow::Cow::Borrowed(import_path.as_str())
                    }
                };

                let govet_addr = self.govet_tool_addr().map_err(GetError::Other)?;

                // The module's `.golangci.yml`/`.golangci.yaml` (at the go.mod
                // root) selects the linters AND opts the module into linting:
                // without it there is no `_lint-analyze` target. The file is a
                // hashed input, so a config edit lints the module again.
                let config_addr = match self.golangci_config_addr(&module_root) {
                    Some(a) => a,
                    None => return Err(GetError::NotFound),
                };
                let config_addr = Some(config_addr);
                let module_path = match &*kind {
                    GoPackageKind::FirstParty { module_path, .. } => module_path.as_str(),
                    GoPackageKind::ThirdParty { module, .. } => module.as_str(),
                    GoPackageKind::Stdlib { .. } => return Err(GetError::NotFound),
                };
                // golangci-lint's `run.go`, never `gotool`, which can be `host` or
                // an addr. It is separate from the cfg's `GoVersion`, which is a
                // language version: `run.go` keeps the patch number, and some
                // gosec rules depend on it.
                let run_go = self
                    .golangci_run_go(&module_root)
                    .map_err(GetError::Other)?;
                // What the config makes the target stage: the toolchain and
                // go.mod, when it enables a linter that reads them, and the files
                // it names.
                let staging = self
                    .lint_staging(&req.request_id, &module_root, config_addr.as_ref())
                    .await
                    .map_err(GetError::Other)?;
                let named_files: Vec<Addr> = staging
                    .named_files
                    .iter()
                    .map(|f| pluginfs::file_addr(f))
                    .collect();
                // heph-govet's working directory, for every unit: the module
                // root, workspace-relative.
                let module_dir = module_root
                    .strip_prefix(&self.workspace_root)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let toolchain = staging.toolchain.then(|| {
                    let rel = Path::new(&module_dir).join("go.mod");
                    (
                        self.go_version.as_str(),
                        pluginfs::file_addr(&rel.to_string_lossy()),
                    )
                });

                let spec = crate::plugingo::driver_lint::build_lint_spec(
                    crate::plugingo::driver_lint::LintParams {
                        addr: addr.clone(),
                        import_path: &unit_import_path,
                        module_path,
                        module_dir: &module_dir,
                        variant,
                        factors: &factors,
                        go_version: &self.go_version,
                        module: pkg.module.as_ref(),
                        run_go: Some(&run_go),
                        transitive_libs: &libs,
                        facts_libs: &facts_libs,
                        src_addrs: &src_addrs,
                        govet_addr: &govet_addr,
                        config_addr: config_addr.as_ref(),
                        toolchain,
                        named_files: &named_files,
                    },
                );
                Ok(GetResponse::new(spec))
            }
            "build" => {
                if pkg.name.as_deref() != Some("main") {
                    return Err(GetError::NotFound);
                }
                target_bin::check_race_binary(addr, &factors).map_err(GetError::Other)?;

                let own_lib_addr = self.build_lib_addr(addr, &vref);
                let transitive = self
                    .collect_transitive_libs(
                        Arc::clone(&req.executor),
                        &pkg.imports,
                        &linker_imports(&factors),
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;
                let libs: Vec<(String, Addr)> =
                    std::iter::once((import_path.clone(), own_lib_addr))
                        .chain(transitive.libs.iter().cloned())
                        .collect();

                let link =
                    pick_link(&req.states, addr.package.as_str()).map_err(GetError::Other)?;
                let spec = target_bin::build_spec(
                    addr.clone(),
                    &import_path,
                    &factors,
                    &libs,
                    &link,
                    &self.go_version,
                );
                Ok(GetResponse::new(spec))
            }
            // Generates testmain.go for the INTERNAL test bin (only `_test` imports).
            // The external (xtest) test bin has its own, because each bin's importcfg
            // can hold only one lib of P. The internal one needs `build_test_lib`,
            // and an xtest cycle needs `build_lib` (normal). One bin for both would
            // fail on the fingerprint mismatch in the cycle case.
            "testmain" => {
                if pkg.test_go_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let pkg_addrs = self
                    .read_golist_package_addrs(Arc::clone(&req.executor), &golist_addr)
                    .await
                    .map_err(GetError::Other)?;
                Ok(GetResponse {
                    meta: None,
                    target_spec: build_testmain_spec(
                        addr.clone(),
                        &golist_addr,
                        &pkg_addrs.test_go_files,
                        &[],
                    ),
                })
            }
            // Generates testmain.go for the EXTERNAL (xtest) test bin (only
            // `_xtest` imports). The `testmain` arm says why there are two.
            "xtestmain" => {
                if pkg.xtest_go_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let pkg_addrs = self
                    .read_golist_package_addrs(Arc::clone(&req.executor), &golist_addr)
                    .await
                    .map_err(GetError::Other)?;
                Ok(GetResponse {
                    meta: None,
                    target_spec: build_testmain_spec(
                        addr.clone(),
                        &golist_addr,
                        &[],
                        &pkg_addrs.xtest_go_files,
                    ),
                })
            }
            // Intermediate test target: compile GoFiles + TestGoFiles in test mode.
            "build_test_lib" => {
                let has_tests = !pkg.test_go_files.is_empty();
                let has_go = !pkg.go_files.is_empty();
                if !has_tests && !has_go {
                    return Err(GetError::NotFound);
                }
                let transitive = self
                    .collect_direct_libs(
                        Arc::clone(&req.executor),
                        &pkg.imports,
                        &pkg.test_imports,
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;

                let pkg_addrs = self
                    .read_golist_package_addrs(Arc::clone(&req.executor), &golist_addr)
                    .await
                    .map_err(GetError::Other)?;

                let has_any_embed = !pkg.embed_patterns.is_empty()
                    || !pkg.embed_files.is_empty()
                    || !pkg.test_embed_patterns.is_empty()
                    || !pkg.test_embed_files.is_empty();
                let embed_golist = if has_any_embed {
                    Some(&golist_addr)
                } else {
                    None
                };

                let mut test_embed_files = pkg_addrs.embed_files.clone();
                test_embed_files.extend(pkg_addrs.test_embed_files.iter().cloned());
                let mut embed_src_addrs = if has_any_embed {
                    compute_embed_src_addrs(addr.package.as_str(), &req.states)
                        .map_err(GetError::Other)?
                } else {
                    Vec::new()
                };
                // As in `build_lib`: the package embeds, but `go list` resolved no
                // file, because a `go_embed_src` pattern made it drop the
                // checked-in ones too (see `pkg_static_embed_glob_addr`).
                if has_any_embed && test_embed_files.is_empty() {
                    embed_src_addrs.push(pkg_static_embed_glob_addr(addr.package.as_str()));
                }
                let spec = target_test::build_test_lib_spec(
                    addr.clone(),
                    &import_path,
                    pkg.name.as_deref().unwrap_or(""),
                    &factors,
                    &transitive.libs,
                    &pkg_addrs.go_files,
                    &pkg_addrs.test_go_files,
                    embed_golist,
                    &test_embed_files,
                    &embed_src_addrs,
                    &self.go_version,
                    &module_rel,
                    pkg.module.as_ref(),
                );
                Ok(GetResponse::new(spec))
            }
            // Intermediate test target: compile XTestGoFiles.
            "build_xtest_lib" => {
                if pkg.xtest_go_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                // xtest (`package P_test`) imports P as an external import. The
                // lib of P it gets (see `xtest_p_lib_name`, which the link of the
                // xtest bin uses too, so that both use the same .a):
                //   - P has in-package tests: P's test variant (`build_test_lib`),
                //     so an `export_test.go` is visible, as under `go test`.
                //   - P has none, or the xtest cycle (Q→P): the plain `build_lib`.
                //     In the cycle that keeps every consumer of P on the same .a.
                //
                // Without GoFiles, P has no `build_lib`:
                //   - with TestGoFiles, it is `build_test_lib`. No cycle is
                //     possible, because nothing else can import P.
                //   - without them (xtest-only), P is not in the importcfg. It
                //     has no symbol that the xtest source could use.
                let transitive = self
                    .collect_direct_libs(
                        Arc::clone(&req.executor),
                        &pkg.xtest_imports,
                        &[],
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;

                let p_lib_name = self
                    .xtest_p_lib_name(
                        Arc::clone(&req.executor),
                        &pkg,
                        &import_path,
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;
                let rewritten_libs: Vec<(String, Addr)> = transitive
                    .libs
                    .iter()
                    .filter_map(|(ip, a)| {
                        if *ip != import_path {
                            return Some((ip.clone(), a.clone()));
                        }
                        p_lib_name.map(|name| {
                            (
                                ip.clone(),
                                self.make_addr_with_name(&addr.package, name, &vref),
                            )
                        })
                    })
                    .collect();

                let pkg_addrs = self
                    .read_golist_package_addrs(Arc::clone(&req.executor), &golist_addr)
                    .await
                    .map_err(GetError::Other)?;

                let xtest_embedding =
                    !pkg.xtest_embed_patterns.is_empty() || !pkg.xtest_embed_files.is_empty();
                let xtest_embed_golist = if xtest_embedding {
                    Some(&golist_addr)
                } else {
                    None
                };

                let embed_src_addrs = if xtest_embedding {
                    compute_embed_src_addrs(addr.package.as_str(), &req.states)
                        .map_err(GetError::Other)?
                } else {
                    Vec::new()
                };
                let spec = target_test::build_xtest_lib_spec(
                    addr.clone(),
                    &import_path,
                    pkg.name.as_deref().unwrap_or(""),
                    &factors,
                    &rewritten_libs,
                    &pkg_addrs.xtest_go_files,
                    xtest_embed_golist,
                    &pkg_addrs.xtest_embed_files,
                    &embed_src_addrs,
                    &self.go_version,
                    &module_rel,
                    pkg.module.as_ref(),
                );
                Ok(GetResponse::new(spec))
            }
            // Compile the INTERNAL testmain.go (imports `_test "P"` only).
            // Direct imports: testmain stdlib + P (via test_lib).
            "build_testmain_lib" => {
                if pkg.test_go_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let transitive = self
                    .collect_direct_libs(
                        Arc::clone(&req.executor),
                        &TESTMAIN_IMPORTS.map(String::from),
                        &[],
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;
                // testmain imports `_test "P"` → importcfg needs P→test_lib.
                let test_lib_addr =
                    self.make_addr_with_name(&addr.package, "build_test_lib", &vref);
                let mut libs = transitive.libs.clone();
                libs.push((import_path.clone(), test_lib_addr));

                let testmain_src_addr =
                    Addr::new(addr.package.clone(), "testmain".to_string(), vref.to_args());
                let spec = target_test::build_testmain_lib_spec(
                    addr.clone(),
                    &factors,
                    &testmain_src_addr,
                    &libs,
                    &self.go_version,
                    &module_rel,
                    pkg.module.as_ref(),
                );
                Ok(GetResponse::new(spec))
            }
            // Compile the EXTERNAL (xtest) testmain.go (imports `_xtest "P_test"` only).
            // Direct imports: testmain stdlib + P_test (via xtest_lib).
            "build_xtestmain_lib" => {
                if pkg.xtest_go_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let transitive = self
                    .collect_direct_libs(
                        Arc::clone(&req.executor),
                        &TESTMAIN_IMPORTS.map(String::from),
                        &[],
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;
                // testmain imports `_xtest "P_test"` → importcfg needs P_test→xtest_lib.
                let xtest_lib_addr =
                    self.make_addr_with_name(&addr.package, "build_xtest_lib", &vref);
                let mut libs = transitive.libs.clone();
                libs.push((format!("{}_test", import_path), xtest_lib_addr));

                let testmain_src_addr = Addr::new(
                    addr.package.clone(),
                    "xtestmain".to_string(),
                    vref.to_args(),
                );
                let spec = target_test::build_testmain_lib_spec(
                    addr.clone(),
                    &factors,
                    &testmain_src_addr,
                    &libs,
                    &self.go_version,
                    &module_rel,
                    pkg.module.as_ref(),
                );
                Ok(GetResponse::new(spec))
            }
            // Link the INTERNAL test bin.
            // importcfg: P=build_test_lib, transitive(P.imports ∪ P.test_imports)=build_lib.
            // Go rejects internal-test cycles, so no transitive importer of P appears here.
            "build_test" => {
                if pkg.test_go_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let test_extra: Vec<String> = pkg
                    .test_imports
                    .iter()
                    .cloned()
                    .chain(TESTMAIN_IMPORTS.map(String::from))
                    .chain(linker_imports(&factors))
                    .collect();
                let transitive = self
                    .collect_transitive_libs(
                        Arc::clone(&req.executor),
                        &pkg.imports,
                        &test_extra,
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;

                // Assemble flat importcfg list: dedup by importpath, then add P→test_lib.
                let mut all_libs: Vec<(String, Addr)> = Vec::new();
                let mut seen: HashSet<&str> = HashSet::new();
                for (ip, a) in &transitive.libs {
                    if *ip == import_path {
                        continue; // P slot reserved for test_lib below
                    }
                    if seen.insert(ip) {
                        all_libs.push((ip.clone(), a.clone()));
                    }
                }
                let test_lib_addr =
                    self.make_addr_with_name(&addr.package, "build_test_lib", &vref);
                all_libs.push((import_path.clone(), test_lib_addr));

                let testmain_lib_addr =
                    self.make_addr_with_name(&addr.package, "build_testmain_lib", &vref);
                let spec = target_test::build_test_spec(
                    addr.clone(),
                    &factors,
                    &testmain_lib_addr,
                    &all_libs,
                    &self.go_version,
                );
                Ok(GetResponse::new(spec))
            }
            // Link the EXTERNAL (xtest) test bin.
            // importcfg: P=the lib xtest_lib was compiled against
            // (`xtest_p_lib_name`: build_test_lib when P has in-package tests,
            // else build_lib), P_test=build_xtest_lib,
            // transitive(P.xtest_imports ∪ P.imports, ∪ P.test_imports with the
            // test lib)=build_lib.
            // The xtest cycle (bsfilter→bsquery) keeps P=build_lib, so every
            // reference to P resolves to the SAME normal .a.
            "build_xtest" => {
                if pkg.xtest_go_files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let p_lib_name = self
                    .xtest_p_lib_name(
                        Arc::clone(&req.executor),
                        &pkg,
                        &import_path,
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;
                // P's test variant links its test files' imports too. Go
                // rejects a test import that imports P, so none of them
                // brings in another archive of P.
                let p_test_imports: &[String] = if p_lib_name == Some("build_test_lib") {
                    &pkg.test_imports
                } else {
                    &[]
                };
                let xtest_root_imports: Vec<String> = pkg
                    .xtest_imports
                    .iter()
                    .chain(&pkg.imports)
                    .chain(p_test_imports)
                    .cloned()
                    .chain(TESTMAIN_IMPORTS.map(String::from))
                    .chain(linker_imports(&factors))
                    .collect();
                // These roots include `pkg.imports`, so the walk finds everything
                // both P and P_test (xtest_lib) need.
                let transitive = self
                    .collect_transitive_libs(
                        Arc::clone(&req.executor),
                        &xtest_root_imports,
                        &[],
                        &vref,
                        &module_root,
                    )
                    .await
                    .map_err(GetError::Other)?;

                let mut all_libs: Vec<(String, Addr)> = Vec::new();
                let mut seen: HashSet<&str> = HashSet::new();
                // The lib of P in the xtest bin must be the one xtest_lib was
                // compiled against (see `xtest_p_lib_name`). In an xtest-only
                // package P has no lib, so no entry names one.
                if let Some(p_lib_name) = p_lib_name {
                    let p_addr = self.make_addr_with_name(&addr.package, p_lib_name, &vref);
                    all_libs.push((import_path.clone(), p_addr));
                    seen.insert(&import_path);
                } else {
                    // Mark P as seen all the same. Otherwise the loop below could
                    // add P's `build_lib`, which does not exist.
                    seen.insert(&import_path);
                }
                let p_test = format!("{}_test", import_path);
                seen.insert(&p_test); // reserve for xtest_lib below
                for (ip, a) in &transitive.libs {
                    if seen.insert(ip) {
                        all_libs.push((ip.clone(), a.clone()));
                    }
                }
                let xtest_lib_addr =
                    self.make_addr_with_name(&addr.package, "build_xtest_lib", &vref);
                all_libs.push((p_test, xtest_lib_addr));

                let testmain_lib_addr =
                    self.make_addr_with_name(&addr.package, "build_xtestmain_lib", &vref);
                let spec = target_test::build_test_spec(
                    addr.clone(),
                    &factors,
                    &testmain_lib_addr,
                    &all_libs,
                    &self.go_version,
                );
                Ok(GetResponse::new(spec))
            }
            // Run the INTERNAL (test) or EXTERNAL (xtest) test bin: the cached
            // runner CI runs, and the entrypoint families over the same
            // binary, all from one `TestRunBase`.
            name => {
                let (binary, use_case) = match (name, target_attached::family(name)) {
                    ("test", _) => (TestBinary::Internal, None),
                    ("xtest", _) => (TestBinary::External, None),
                    (_, Some((binary, use_case))) => (binary, Some(use_case)),
                    _ => return Err(GetError::NotFound),
                };
                let files = match binary {
                    TestBinary::Internal => &pkg.test_go_files,
                    TestBinary::External => &pkg.xtest_go_files,
                };
                if files.is_empty() {
                    return Err(GetError::NotFound);
                }
                let pkg_path = addr.package.as_str();
                let test_env = pick_test_env(&req.states, pkg_path).map_err(GetError::Other)?;
                let data_query_addr = go_test_data_query_addr(pkg_path);
                // A debug family runs the variant's debug tree: the binary
                // `dlv test` would build, every package at `-N -l`. Every
                // archive beneath it has `debug=1` too, so the tree is separate
                // from `:test`'s. It is built only when a debug family runs, and
                // every debug family of the variant shares it.
                let binary_vref = vref
                    .clone()
                    .with_debug(vref.debug || use_case == Some(UseCase::Debug));
                let base = target_test::TestRunBase {
                    build_test_addr: self.make_addr_with_name(
                        &addr.package,
                        binary.build_name(),
                        &binary_vref,
                    ),
                    data_query_addr: &data_query_addr,
                    test_env: &test_env,
                };
                let Some(use_case) = use_case else {
                    check_test_resources(&test_env, addr).map_err(GetError::Other)?;
                    let spec = target_test::test_spec_from(addr.clone(), &base, factors.race);
                    // A race run carries no meta: the lenses run the ordinary
                    // binary, and `▶ Test package` is the ordinary suite.
                    let meta = if factors.race {
                        None
                    } else {
                        target_attached::runner_meta(binary, pkg_path, files)
                            .map_err(GetError::Other)?
                    };
                    return Ok(GetResponse::with_meta(spec, meta));
                };
                // An entrypoint refuses `runner`. So when the package or the
                // plugin sets one, the package has only `test`/`xtest`. `list`
                // does not list the entrypoint families then either.
                if test_env.runner.is_some() || self.runner.is_some() {
                    return Err(GetError::NotFound);
                }
                let spec = target_attached::entrypoint_spec(
                    addr.clone(),
                    &base,
                    use_case,
                    delve::DebugHost::CURRENT,
                    self.dlv.as_deref(),
                );
                let meta = target_attached::entrypoint_meta(
                    binary,
                    use_case,
                    pkg_path,
                    files,
                    self.dlv.is_some(),
                )
                .map_err(GetError::Other)?;
                Ok(GetResponse::with_meta(spec, meta))
            }
        }
    }

    /// Generate the `_golist` target spec without executing go list.
    fn get_golist_spec(
        &self,
        addr: Addr,
        kind: &GoPackageKind,
        factors: &Factors,
        states: &[State],
    ) -> anyhow::Result<GetResponse> {
        let spec = match kind {
            GoPackageKind::FirstParty {
                import_path,
                module_root,
                ..
            } => {
                let module_root_rel = module_root
                    .strip_prefix(&self.workspace_root)
                    .unwrap_or(module_root);
                let go_mod_addr = Addr::new(
                    hmodel::htpkg::PkgBuf::from(module_root_rel.to_string_lossy().as_ref()),
                    "_go_mod".to_string(),
                    Default::default(),
                );
                // The sources come from a pluginfs glob, not from a target whose
                // spec reads `_golist`: such a dep would deadlock.
                let pkg = addr.package.as_str();
                let src_glob = if pkg.is_empty() {
                    "*.go".to_string()
                } else {
                    format!("{}/*.go", pluginfs::escape_fs_literal(pkg))
                };
                let go_src_glob_addr = pluginfs::glob_addr(&src_glob, &[]);
                // The non-Go files, the `go_src` codegen query and
                // `go_codegen_deps`. `go list` needs them to resolve `//go:embed`
                // patterns into `EmbedFiles`.
                let extra_src_addrs = compute_pkg_src_addrs(pkg, states)?;
                // `-test` is only worth its cost where a test field can be read
                // back. Codegen can produce a `_test.go` that is not on disk when
                // the spec is built. So a package with extra sources always gets
                // the flag, and the scan of the disk decides only for a package
                // whose sources are all static.
                let has_test_files =
                    !extra_src_addrs.is_empty() || self.package_has_test_files_on_disk(pkg);
                target_golist::build_spec_firstparty(
                    addr,
                    import_path,
                    factors,
                    &self.go_version,
                    &module_root_rel.to_string_lossy(),
                    &go_mod_addr,
                    &go_src_glob_addr,
                    &extra_src_addrs,
                    has_test_files,
                )?
            }
            GoPackageKind::ThirdParty {
                module,
                version,
                subpath,
                module_root,
            } => {
                let import_path = if subpath.is_empty() {
                    module.clone()
                } else {
                    format!("{}/{}", module, subpath)
                };
                let module_root_rel = module_root
                    .strip_prefix(&self.workspace_root)
                    .unwrap_or(module_root);
                let go_mod_addr = Addr::new(
                    hmodel::htpkg::PkgBuf::from(module_root_rel.to_string_lossy().as_ref()),
                    "_go_mod".to_string(),
                    Default::default(),
                );
                let base_pkg = module_root_rel.to_string_lossy();
                let download_addr = encode_thirdparty_download(module, version, &base_pkg);
                target_golist::build_spec_thirdparty(
                    addr,
                    &import_path,
                    factors,
                    &self.go_version,
                    &module_root_rel.to_string_lossy(),
                    &go_mod_addr,
                    &download_addr,
                )?
            }
            GoPackageKind::Stdlib { import_path } => {
                target_golist::build_spec_stdlib(addr, import_path, factors, &self.go_version)?
            }
        };
        Ok(GetResponse::new(spec))
    }

    fn get_stdlib(
        &self,
        addr: Addr,
        import_path: &str,
        factors: &Factors,
        vref: &VariantRef,
    ) -> Result<GetResponse, GetError> {
        match addr.name.as_str() {
            "build_lib" => {
                let spec = target_std::build_spec(addr, import_path, factors, vref);
                Ok(GetResponse::new(spec))
            }
            _ => Err(GetError::NotFound),
        }
    }

    /// The caches that need a runtime, made by the first call that uses one.
    fn memos(&self) -> &Memos {
        self.memos.get_or_init(|| {
            let runtime = self.runtime.clone();
            let runtime = runtime.unwrap_or_else(tokio::runtime::Handle::current);
            Memos {
                pkg: Memoizer::with_tag_task("pkg_cache", runtime.clone()),
                pkg_addrs: Memoizer::with_tag_task("pkg_addrs_cache", runtime.clone()),
                lint_staging: lint_staging::StagingCache::new(runtime),
            }
        })
    }

    /// Read and parse the single package from a `_golist` target's output artifact.
    async fn read_golist_package(
        &self,
        executor: Arc<dyn ProviderExecutor>,
        golist_addr: &Addr,
    ) -> anyhow::Result<Arc<GoPackage>> {
        read_golist_cached(
            &self.memos().pkg,
            executor,
            golist_addr,
            "package.bin",
            |data| {
                let pkg = decode_go_package(data)?;
                // For a package with no buildable files, `go list -e` reports a
                // JSON entry that has an `Error` and no `GoFiles`. Return a
                // typed error for it, so every consumer can map it to
                // `NotFound`.
                //
                // A package that has only external test files (`package
                // pkg_test`) is not such a case. `go list -test` reports its
                // primary entry without an `Error`, so its xtest targets stay
                // reachable.
                if pkg.go_files.is_empty() && pkg.error.is_some() {
                    return Err(anyhow::Error::new(NoGoFilesError {
                        import_path: pkg.import_path.clone(),
                    }));
                }
                Ok(pkg)
            },
        )
        .await
    }

    /// Read and parse the driver-resolved per-file addresses from a `_golist`
    /// target's output artifact.
    async fn read_golist_package_addrs(
        &self,
        executor: Arc<dyn ProviderExecutor>,
        golist_addr: &Addr,
    ) -> anyhow::Result<Arc<PackageAddrs>> {
        read_golist_cached(
            &self.memos().pkg_addrs,
            executor,
            golist_addr,
            "package_addrs.bin",
            decode_package_addrs,
        )
        .await
    }

    fn build_lib_addr(&self, addr: &Addr, vref: &VariantRef) -> Addr {
        self.make_addr_with_name(&addr.package, "build_lib", vref)
    }

    /// Put this provider's `runner` on a generated target.
    ///
    /// Applies to **every** target this plugin generates that can accept one, not
    /// only those of the `go.*` drivers: bash targets run `go` too. If only some
    /// of them ran in the environment, a `gotool = "host"` build would mix two
    /// toolchains. The compiler then rejects the objects: `could not import fmt
    /// (object is [... go1.26.2 ...] expected [... go1.26.5 ...])`.
    ///
    /// Only for a driver in [`RUNNER_AWARE_DRIVERS`]: a key that a driver does
    /// not know is a parse error, not an ignored field.
    ///
    /// Never overwrites. A `runner` already on the spec comes from something more
    /// specific than an option of the plugin: `provider_state(provider = "go",
    /// test = {"runner": ...})`, with which a package runs its tests somewhere
    /// other than its build.
    ///
    /// Removes `PATH` from `runtime_pass_env`. A host toolchain puts it there so
    /// that the sandbox finds the host's `go`. But a target's own environment
    /// wins over the runner's, so under a runner the host's `PATH` would select
    /// the host's `go` inside the runner's environment. The rest of the list
    /// stays: it configures the module cache and the proxy, which the download
    /// target shares with the host on purpose.
    fn apply_runner(&self, spec: &mut hplugin::provider::TargetSpec) {
        let Some(runner) = self.runner.as_deref() else {
            return;
        };
        if !RUNNER_AWARE_DRIVERS.contains(&spec.driver.as_str()) {
            return;
        }
        if spec.config.contains_key("runner") {
            return;
        }
        spec.config
            .insert("runner".to_string(), Value::String(runner.to_string()));
        if let Some(Value::List(names)) = spec.config.get_mut("runtime_pass_env") {
            names.retain(|v| !matches!(v, Value::String(s) if s == "PATH"));
        }
    }

    /// Addr of the `heph-govet` binary the lint and format targets exec: the
    /// `govet` option (default: the plugin's own, see [`govet`]).
    ///
    /// The tool runs on the build host, whatever GOOS/GOARCH it analyzes. So an
    /// addr without args gets the factors of the *host*, not of the analyzed
    /// target: `//tools/heph-govet:build` builds for the host. An addr that has
    /// args is used as it is. The default is one: its arg is a plugin file's
    /// `path`.
    fn govet_tool_addr(&self) -> anyhow::Result<Addr> {
        let addr = govet::parse(&self.govet)?;
        if !addr.args.is_empty() {
            return Ok(addr);
        }
        let host_args = BTreeMap::from([
            ("goos".to_string(), current_goos()),
            ("goarch".to_string(), current_goarch()),
        ]);
        Ok(Addr::new(
            addr.package.clone(),
            addr.name.clone(),
            host_args,
        ))
    }

    fn make_addr_with_name(
        &self,
        package: &hmodel::htpkg::PkgBuf,
        name: &str,
        vref: &VariantRef,
    ) -> Addr {
        Addr::new(package.clone(), name.to_string(), vref.to_args())
    }

    /// Spec for the variant-free `format` / `format-check` targets. `Ok(None)`
    /// means "no such target here" (the caller maps it to `NotFound`).
    ///
    /// Formatting is syntactic, so this does **not** go through `_golist`. `go
    /// list` reports only the `GoFiles` that one `GOOS`/`GOARCH`/`-tags`
    /// selects. A file its constraints exclude (`foo_windows.go` in a workspace
    /// that builds only for linux) and every `_test.go` file would never be
    /// formatted. The package directory holds all of them.
    fn get_format(&self, addr: &Addr, kind: &GoPackageKind) -> anyhow::Result<Option<GetResponse>> {
        // Only first-party packages have a `format`: the sources of the others
        // are not the workspace's to rewrite.
        let GoPackageKind::FirstParty {
            module_root,
            module_path,
            ..
        } = kind
        else {
            return Ok(None);
        };

        // The target has no variant, so `format@v=NAME` names no target. It is not
        // found (`None`), not an error: `heph tool gc` must be able to delete the
        // cache entries of such an address (see the variant-arg check in `get`).
        if let Some(bad) = addr.args.keys().next() {
            tracing::debug!(
                addr = %addr.format(),
                arg = %bad,
                "format target is variant-free and takes no addr args: not found",
            );
            return Ok(None);
        }

        // Format only where the module opts in with a golangci config, as for
        // lint. The config also holds the settings of the formatters
        // (gofumpt/goimports).
        let Some(config_addr) = self.golangci_config_addr(module_root) else {
            return Ok(None);
        };

        // The sources themselves are read through an fs glob target (see
        // `driver_format::format_sources_addr`), so the fs driver decides which
        // files are sources, and leaves generated files out. This check only
        // decides whether there is a target, and leaves nothing out: a package
        // of only generated `.go` files gets a `format` that stages nothing and
        // writes nothing.
        if !self.package_has_go_files_on_disk(addr.package.as_str())? {
            return Ok(None);
        }

        let govet_addr = self.govet_tool_addr()?;
        let run_go = self.golangci_run_go(module_root)?;
        // gci's `localmodule` and gofumpt's language version come from the
        // package's module, as the lint targets get them. It gets nothing else:
        // a format target stages no toolchain.
        let params = crate::plugingo::driver_format::FormatParams {
            addr: addr.clone(),
            govet_addr: &govet_addr,
            config_addr: Some(&config_addr),
            module_path,
            run_go: &run_go,
        };
        let target_spec = if addr.name == "format" {
            crate::plugingo::driver_format::build_format_spec(params)
        } else {
            crate::plugingo::driver_format::build_format_check_spec(params)
        };
        Ok(Some(GetResponse::new(target_spec)))
    }

    /// `test_gen`, and the hidden target that renames its second binary.
    ///
    /// Order matters: what `gen` says is checked before anything is skipped, so
    /// a mistake in it is an error and never a missing target.
    async fn get_test_gen(
        &self,
        req: &GetRequest,
        kind: &GoPackageKind,
        module_root: &str,
    ) -> Result<GetResponse, GetError> {
        let addr = &req.addr;
        let pkg_path = addr.package.as_str();
        // Not found rather than an error for an arg that names nothing, as for
        // every other go target: `heph tool gc` reclaims only those.
        let args: Vec<&str> = addr.args.keys().map(String::as_str).collect();
        let args_fit = if addr.name == TEST_GEN {
            matches!(args.as_slice(), [] | ["v"])
        } else {
            args == ["v", "vp"]
        };
        if !matches!(kind, GoPackageKind::FirstParty { .. }) || !args_fit {
            return Err(GetError::NotFound);
        }
        let Some(generated) = test_gen::gen_of(&req.states, pkg_path, &self.heph_prefixes)
            .with_context(|| addr.format())
            .map_err(GetError::Other)?
        else {
            return Err(GetError::NotFound);
        };
        let sibling = |name: &str, args| Addr::new(addr.package.clone(), name.to_string(), args);
        if addr.name == XTEST_BINARY_TARGET {
            let build = sibling(TestBinary::External.build_name(), addr.args.clone());
            return Ok(GetResponse::new(target_test::xtest_binary_spec(
                addr.clone(),
                &build,
            )));
        }

        let (vref, run) = test_gen::pick_variant(addr, &generated, &req.states, module_root)
            .map_err(GetError::Other)?;
        let golist_addr = self.make_addr_with_name(&addr.package, "_golist", &vref);
        let pkg = match self
            .read_golist_package(Arc::clone(&req.executor), &golist_addr)
            .await
        {
            Ok(pkg) => pkg,
            Err(e) if downcast_chain_ref::<NoGoFilesError>(&e).is_some() => {
                return Err(GetError::NotFound);
            }
            Err(e) => return Err(GetError::Other(e)),
        };
        let (binary, second) = match (pkg.test_go_files.is_empty(), pkg.xtest_go_files.is_empty()) {
            (true, true) => return Err(GetError::NotFound),
            (false, true) => (TestBinary::Internal, None),
            (true, false) => (TestBinary::External, None),
            (false, false) => (
                TestBinary::Internal,
                Some(sibling(XTEST_BINARY_TARGET, vref.to_args())),
            ),
        };
        test_gen::refuse_overlap_below(addr, &run, &req.states, req.executor.as_ref())
            .await
            .map_err(GetError::Other)?;

        let test_env = pick_test_env(&req.states, pkg_path).map_err(GetError::Other)?;
        check_test_resources(&test_env, addr).map_err(GetError::Other)?;
        let base = target_test::TestRunBase {
            build_test_addr: self.make_addr_with_name(&addr.package, binary.build_name(), &vref),
            data_query_addr: &go_test_data_query_addr(pkg_path),
            test_env: &test_env,
        };
        let spec = target_test::test_gen_spec(addr.clone(), &base, second.as_ref(), &run);
        let meta =
            target_attached::test_gen_meta(run.description(), pkg_path).map_err(GetError::Other)?;
        Ok(GetResponse::with_meta(spec, meta))
    }

    /// Whether the package directory holds any `_test.go` file, read through the
    /// shared walk cache so an unchanged tree costs no `readdir`. It decides
    /// whether a first-party `_golist` passes `-test` (see
    /// [`target_golist::build_spec_firstparty`]).
    ///
    /// A directory that cannot be listed counts as `true`. A `-test` that is not
    /// needed is only slow, but a test embed that is not resolved fails the
    /// build. `go list` then reads the directory itself and reports the error.
    fn package_has_test_files_on_disk(&self, pkg: &str) -> bool {
        let dir = if pkg.is_empty() {
            self.workspace_root.clone()
        } else {
            self.workspace_root.join(pkg)
        };
        match self.walker.read_dir(&dir) {
            Ok(listing) => listing
                .entries
                .iter()
                .any(|e| e.kind == EntryKind::File && e.name.ends_with("_test.go")),
            Err(_) => true,
        }
    }

    /// Whether `pkg`'s directory directly holds any `.go` file. Without one, the
    /// package has no `format` target.
    ///
    /// Build constraints are not applied (see [`Self::get_format`]), and
    /// generated files count too: the fs glob decides which files are sources
    /// when the target runs.
    fn package_has_go_files_on_disk(&self, pkg: &str) -> anyhow::Result<bool> {
        let dir = if pkg.is_empty() {
            self.workspace_root.clone()
        } else {
            self.workspace_root.join(pkg)
        };
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(anyhow::Error::new(e).context(format!("read go pkg dir {dir:?}"))),
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("read go pkg dir entry in {dir:?}"))?;
            let is_go = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".go"));
            if is_go && entry.path().is_file() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Spec for the user-facing `lint-check` (gate) and `lint` (fixer) targets,
    /// and for the lint inspect target. Each is one bare addr per package. It
    /// aggregates the `_lint-analyze` units of every variant that the package or
    /// an ancestor within its module declares.
    ///
    /// The user does not select a variant (see
    /// [`VARIANT_AGGREGATE_TARGET_NAMES`]), because the lint rules do not depend
    /// on it. One variant would cover only some of the package's files:
    /// `foo_windows.go` would silently not be linted on another OS. Every
    /// variant would also have its own fixer, and all of them would declare the
    /// same source files as `codegen = in_place` outputs.
    ///
    /// A variant whose build constraints leave the package with no Go files is
    /// skipped: it has no `_lint-analyze` target to depend on. If no variant is
    /// left, the target is `NotFound`.
    async fn get_lint_aggregate(
        self: Arc<Self>,
        req: &GetRequest,
        kind: &GoPackageKind,
        module_root: &str,
    ) -> Result<GetResponse, GetError> {
        let addr = &req.addr;

        // Only first-party packages are linted: the others have no golangci
        // config of the workspace to opt in with.
        let GoPackageKind::FirstParty {
            module_root: module_root_path,
            ..
        } = kind
        else {
            return Err(GetError::NotFound);
        };

        // The target has no variant, so an addr with `@v=`/`@vp=` names no target.
        // It is not found, not an error: `heph tool gc` must be able to delete the
        // cache entries of such an address (see the variant-arg check in `get`).
        if let Some(bad) = addr.args.keys().next() {
            tracing::debug!(
                addr = %addr.format(),
                arg = %bad,
                "lint target takes no addr args (use a bare name; the per-variant \
                 unit is `:_lint-analyze@v=NAME,vp=PKG`): not found",
            );
            return Err(GetError::NotFound);
        }

        // Lint only where the module opts in with a golangci config. The config is
        // a hash-only dep, so a change to it changes the key of the gate and of
        // the fixer directly.
        let Some(config_addr) = self.golangci_config_addr(module_root_path) else {
            return Err(GetError::NotFound);
        };

        let vrefs: Vec<VariantRef> =
            variant::ancestry_variants_with_factors(&req.states, module_root)
                .into_iter()
                .map(|(v, _)| v)
                .collect();

        // One `_golist` read per variant, all at once: they are independent, and
        // cached by the engine (the `_lint-analyze` targets read the same ones).
        // A package whose tests are off (`test = False`) is linted without them:
        // its test units are not targets (see `TEST_TARGET_NAMES`).
        let lint_tests = !pick_test_skip(&req.states, addr.package.as_str());
        let per_variant = futures::future::try_join_all(vrefs.iter().map(|vref| {
            let this = Arc::clone(&self);
            let executor = Arc::clone(&req.executor);
            let golist_addr = self.make_addr_with_name(&addr.package, "_golist", vref);
            async move {
                match this.read_golist_package(executor, &golist_addr).await {
                    Ok(pkg) => {
                        let units = lint_units(&pkg, lint_tests);
                        // The variant's constraints leave no Go files to analyze.
                        if units.is_empty() {
                            return anyhow::Ok(None);
                        }
                        anyhow::Ok(Some((vref.clone(), pkg, golist_addr, units)))
                    }
                    Err(e) if downcast_chain_ref::<NoGoFilesError>(&e).is_some() => {
                        anyhow::Ok(None)
                    }
                    Err(e) => Err(e),
                }
            }
        }))
        .await
        .map_err(GetError::Other)?;

        let analyzed: Vec<(VariantRef, Arc<GoPackage>, Addr, Vec<LintVariant>)> =
            per_variant.into_iter().flatten().collect();
        if analyzed.is_empty() {
            return Err(GetError::NotFound);
        }

        // Each build variant's units: plain, test and xtest. `build` is made of
        // the addr args of the variant, so all units of one variant have the same
        // one. With it, under `run.tests`, the gate drops the plain report of a
        // build that also has a test report. It is only compared for equality.
        let this = &*self;
        let analyze_addrs: Vec<crate::plugingo::driver_lint::ReportDep> = analyzed
            .iter()
            .flat_map(|(vref, _, _, units)| {
                let build = vref
                    .to_args()
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(",");
                units
                    .iter()
                    .map(move |unit| crate::plugingo::driver_lint::ReportDep {
                        analyze: this.make_addr_with_name(
                            &addr.package,
                            unit.analyze_target_name(),
                            vref,
                        ),
                        build: build.clone(),
                    })
            })
            .collect();

        if addr.name == "lint-check" {
            let spec = crate::plugingo::driver_lint::build_lint_gate_spec(
                addr.clone(),
                &analyze_addrs,
                Some(&config_addr),
            );
            return Ok(GetResponse::new(spec));
        }

        if addr.name == LINT_INSPECT_TARGET {
            let GoPackageKind::FirstParty { module_path, .. } = kind else {
                return Err(GetError::NotFound);
            };
            let govet_addr = self.govet_tool_addr().map_err(GetError::Other)?;
            // `run.go`'s default as the analyze units see it: go.mod's
            // `toolchain`, else its `go` directive (`-heph-run-go`).
            let run_go = self
                .golangci_run_go(module_root_path)
                .map_err(GetError::Other)?;
            let spec = crate::plugingo::driver_lint_inspect::build_lint_inspect_spec(
                addr.clone(),
                &analyze_addrs,
                &govet_addr,
                &config_addr,
                module_path,
                &run_go,
            );
            return Ok(GetResponse::new(spec));
        }

        // The fixer also stages the sources it rewrites: those of all variants
        // and of all units, tests included. A file that one variant's constraints
        // exclude is linted under another, so it can get a fix. The engine writes
        // a fix back only to a declared output.
        //
        // A file that another target builds is left out: written into the tree,
        // it would go stale there.
        let addrs_per_variant =
            futures::future::try_join_all(analyzed.iter().map(|(_, _, golist_addr, _)| {
                self.read_golist_package_addrs(Arc::clone(&req.executor), golist_addr)
            }))
            .await
            .map_err(GetError::Other)?;

        // From file name to source addr. All files of a Go package are in one
        // directory, so a file name is unique in it. `resolve_package_addrs` keeps
        // the order, so `pkg_addrs.go_files[i]` is the addr of `pkg.go_files[i]`.
        // The `BTreeMap` gives both lists of the spec one stable order, so the
        // target's input hash is reproducible.
        let mut by_file: BTreeMap<String, String> = BTreeMap::new();
        for ((_, pkg, _, units), pkg_addrs) in analyzed.iter().zip(addrs_per_variant.iter()) {
            for unit in units {
                let (files, srcs) = match unit {
                    LintVariant::Plain => (&pkg.go_files, &pkg_addrs.go_files),
                    LintVariant::Test => (&pkg.test_go_files, &pkg_addrs.test_go_files),
                    LintVariant::Xtest => (&pkg.xtest_go_files, &pkg_addrs.xtest_go_files),
                };
                for (file, src) in files.iter().zip(srcs) {
                    let from = hplugin::driver::TargetAddr::parse(src, &PkgBuf::from(""))
                        .with_context(|| format!("parse the source addr of {file}: {src}"))
                        .map_err(GetError::Other)?;
                    if pluginfs::is_fs_addr(&from.r#ref) {
                        by_file.entry(file.clone()).or_insert_with(|| src.clone());
                    }
                }
            }
        }
        let go_files: Vec<String> = by_file.keys().cloned().collect();
        let src_addrs: Vec<String> = by_file.into_values().collect();

        let spec = crate::plugingo::driver_lint::build_lint_fix_spec(
            addr.clone(),
            &analyze_addrs,
            &src_addrs,
            &go_files,
            Some(&config_addr),
        );
        Ok(GetResponse::new(spec))
    }

    /// The target whose `lint.facts` an analysis unit reads for the import
    /// whose archive is `dep` (a `build_lib`/`build_test_lib` addr), with the
    /// same args:
    ///
    /// - a first-party package in a module with a golangci config: its analyze
    ///   unit, the one its archive compiles (the test unit for a test lib);
    /// - a standard package: the one std facts target of its variant
    ///   (`@heph/go/std:_lint-facts`), whose directory holds every standard
    ///   package's facts;
    /// - any other package: its `_lint-facts`, the fixed producer set under the
    ///   default config. The importer's config is not an input of it, so an edit
    ///   of a config does not change any `_lint-facts` key.
    ///
    /// None for a first-party test lib in a module without a config: the
    /// importer keeps the stand-in for it, which has types only. Only an
    /// external test unit imports a test lib, that of its own package (see
    /// `lint_xtest_p_lib_name`).
    fn lint_facts_addr(&self, dep: &Addr) -> Option<Addr> {
        use crate::plugingo::driver_lint::LintVariant;
        use crate::plugingo::driver_lint_facts::LINT_FACTS_TARGET;
        let with_name = |name: &str| {
            Some(Addr::new(
                dep.package.clone(),
                name.to_string(),
                dep.args.clone(),
            ))
        };
        let pkg = dep.package.as_str();
        if pkg.starts_with("@heph/go/std/") {
            return Some(crate::plugingo::driver_lint_std_facts::std_facts_addr(
                dep.args.clone(),
            ));
        }
        let linted = is_firstparty_pkg(pkg)
            && self
                .pkgs
                .find_go_mod(&self.workspace_root.join(pkg))
                .is_some_and(|(dep_module_root, _)| {
                    self.golangci_config_addr(&dep_module_root).is_some()
                });
        let test_lib = dep.name == "build_test_lib";
        match (linted, test_lib) {
            (true, true) => with_name(LintVariant::Test.analyze_target_name()),
            (true, false) => with_name(LintVariant::Plain.analyze_target_name()),
            (false, true) => None,
            (false, false) => with_name(LINT_FACTS_TARGET),
        }
    }

    /// The addr of the module's golangci-lint config, if the module root (the
    /// `go.mod` directory) holds one. A `.golangci.yml`/`.golangci.yaml` there
    /// opts the module into linting: a module without one has no lint or format
    /// targets. The returned addr (a workspace-relative `fs:file`) is a hashed
    /// input of those targets, so editing the config lints the module again.
    fn golangci_config_addr(&self, module_root: &Path) -> Option<Addr> {
        for name in [".golangci.yml", ".golangci.yaml"] {
            let abs = module_root.join(name);
            if abs.exists() {
                let rel = abs.strip_prefix(&self.workspace_root).unwrap_or(&abs);
                return Some(pluginfs::file_addr(&rel.to_string_lossy()));
            }
        }
        None
    }

    /// What the module's golangci config makes its analyze targets stage (see
    /// [`lint_staging`]). The config is read off the async runtime, once per
    /// request and file version for all of the module's analyze targets
    /// ([`lint_staging::StagingCache`]). A config edit reaches the next spec.
    async fn lint_staging(
        &self,
        request_id: &str,
        module_root: &Path,
        config_addr: Option<&Addr>,
    ) -> anyhow::Result<Arc<lint_staging::LintStaging>> {
        let Some(config_addr) = config_addr else {
            return Ok(Arc::default());
        };
        let rel = config_addr
            .args
            .get("f")
            .with_context(|| format!("config addr {} names no file", config_addr.format()))?;
        self.memos()
            .lint_staging
            .get(
                request_id,
                &self.workspace_root,
                module_root,
                self.workspace_root.join(rel),
            )
            .await
    }

    /// Build the cache key for `collect_*_libs`. Imports are sorted and deduped,
    /// so the same set in another order finds the same entry.
    fn libs_key(
        root_imports: &[String],
        extra_imports: &[String],
        vref: &VariantRef,
        module_root: &Path,
        transitive: bool,
    ) -> LibsKey {
        let mut imports: Vec<String> = root_imports.to_vec();
        imports.sort();
        imports.dedup();
        let mut extra: Vec<String> = extra_imports.to_vec();
        extra.sort();
        extra.dedup();
        LibsKey {
            imports,
            extra,
            vref: vref.clone(),
            module_root: module_root.to_path_buf(),
            transitive,
        }
    }

    /// Collect all transitive lib addresses for a package's imports
    /// (`root_imports`, plus `extra_imports`): everything they reach, deps
    /// first (see [`Self::import_closure`]).
    async fn collect_transitive_libs(
        &self,
        executor: Arc<dyn ProviderExecutor>,
        root_imports: &[String],
        extra_imports: &[String],
        vref: &VariantRef,
        module_root: &Path,
    ) -> anyhow::Result<Arc<TransitiveDeps>> {
        self.collect_libs(
            executor,
            root_imports,
            extra_imports,
            vref,
            module_root,
            true,
        )
        .await
    }

    /// Resolve direct imports only (no recursion). A compile step needs no more.
    async fn collect_direct_libs(
        &self,
        executor: Arc<dyn ProviderExecutor>,
        root_imports: &[String],
        extra_imports: &[String],
        vref: &VariantRef,
        module_root: &Path,
    ) -> anyhow::Result<Arc<TransitiveDeps>> {
        self.collect_libs(
            executor,
            root_imports,
            extra_imports,
            vref,
            module_root,
            false,
        )
        .await
    }

    /// Choose which lib of P (the package `pkg`, at `import_path`) the
    /// external test package compiles against. `build_xtest_lib` and the
    /// `build_xtest` link both ask, so the archive the xtest's export data
    /// names is the one the linker gets.
    ///
    /// `go test` compiles the xtest against P's test variant (`p [p.test]`,
    /// `build_test_lib`) whenever P has in-package test files, so the xtest
    /// sees what an `export_test.go` exports. heph does the same, except in one
    /// case. When something the xtest imports itself imports P (the xtest
    /// cycle, `bsfilter_test → bsquery → bsfilter`), `go test` recompiles that
    /// importer against `p [p.test]` too. heph does not, so that importer's
    /// archive names the plain P, and the link would reject a test-variant P
    /// with a fingerprint mismatch. There P stays `build_lib`, and an
    /// `export_test.go` identifier is not visible to the xtest.
    ///
    /// Without in-package tests the test variant is the plain package:
    /// [`pick_xtest_p_lib_name`].
    async fn xtest_p_lib_name(
        &self,
        executor: Arc<dyn ProviderExecutor>,
        pkg: &GoPackage,
        import_path: &str,
        vref: &VariantRef,
        module_root: &Path,
    ) -> anyhow::Result<Option<&'static str>> {
        if pkg.test_go_files.is_empty() || pkg.go_files.is_empty() {
            return Ok(pick_xtest_p_lib_name(pkg));
        }
        let others: Vec<String> = pkg
            .xtest_imports
            .iter()
            .filter(|ip| *ip != import_path)
            .cloned()
            .collect();
        let closure = self
            .collect_transitive_libs(executor, &others, &[], vref, module_root)
            .await
            .with_context(|| format!("walking the imports of {import_path}'s external tests"))?;
        let cycle = closure.libs.iter().any(|(ip, _)| ip == import_path);
        Ok(Some(if cycle { "build_lib" } else { "build_test_lib" }))
    }

    async fn collect_libs(
        &self,
        executor: Arc<dyn ProviderExecutor>,
        root_imports: &[String],
        extra_imports: &[String],
        vref: &VariantRef,
        module_root: &Path,
        transitive: bool,
    ) -> anyhow::Result<Arc<TransitiveDeps>> {
        let key = Self::libs_key(root_imports, extra_imports, vref, module_root, transitive);
        if let Some(libs) = self.libs_cache.read().get(&key) {
            return Ok(Arc::clone(libs));
        }
        // Boxed: `handle_get` awaits this from many arms, and each would
        // otherwise hold the whole walk's future.
        let libs = Box::pin(self.resolve_libs(executor, &key)).await?;
        // The first to finish wins, so everyone shares one copy.
        Ok(Arc::clone(
            self.libs_cache
                .write()
                .entry(key)
                .or_insert_with(|| Arc::new(libs)),
        ))
    }

    /// golangci-lint's `run.go` default for the module at `module_root`, as
    /// heph-govet's `-heph-run-go` takes it: go.mod's `toolchain`, else `go`
    /// plus its `go` directive.
    fn golangci_run_go(&self, module_root: &Path) -> anyhow::Result<String> {
        let go_mod = self.load_go_mod(module_root)?;
        Ok(go_mod.toolchain.clone().unwrap_or_else(|| {
            format!(
                "go{}",
                go_mod
                    .go_version
                    .as_deref()
                    .unwrap_or(crate::plugingo::driver_lint::GOLANGCI_DEFAULT_GO_VERSION)
            )
        }))
    }

    fn load_go_mod(&self, module_root: &Path) -> anyhow::Result<Arc<GoModData>> {
        let go_mod_path = module_root.join("go.mod");
        if let Some(hit) = self.go_mod_cache.read().get(&go_mod_path) {
            return Ok(Arc::clone(hit));
        }
        let data = if go_mod_path.exists() {
            // Not moved to the blocking pool: this is one small read per module,
            // from a sync function.
            let content = hproc::process_supervisor::block_or_inline(
                enclose!((go_mod_path) move || std::fs::read_to_string(&go_mod_path)),
            )
            .with_context(|| format!("reading {}", go_mod_path.display()))?;

            // Start from go.mod's requires, then add the modules that are only in
            // go.sum. A go.mod that is not tidy, or is older than Go 1.17, omits
            // indirect requires. Without go.sum, the transitive imports of a
            // thirdparty package (e.g. golang.org/x/net behind oauth2) would
            // resolve to no module version and be missing from the importcfg. A
            // module that go.mod pins keeps that version, which is the
            // authoritative one.
            let mut requires = parse_go_mod_requires(&content);
            let go_sum_path = module_root.join("go.sum");
            if go_sum_path.exists() {
                let sum_content = hproc::process_supervisor::block_or_inline(
                    enclose!((go_sum_path) move || std::fs::read_to_string(&go_sum_path)),
                )
                .with_context(|| format!("reading {}", go_sum_path.display()))?;
                let known: std::collections::HashSet<&str> =
                    requires.iter().map(|(m, _)| m.as_str()).collect();
                let extra: Vec<(String, String)> = parse_go_sum_modules(&sum_content)
                    .into_iter()
                    .filter(|(m, _)| !known.contains(m.as_str()))
                    .collect();
                requires.extend(extra);
            }

            Arc::new(GoModData {
                requires,
                module_path: parse_go_mod_module_path(&content).unwrap_or_default(),
                go_version: parse_go_mod_go_version(&content),
                toolchain: parse_go_mod_toolchain(&content),
            })
        } else {
            Arc::new(GoModData {
                requires: Vec::new(),
                module_path: String::new(),
                go_version: None,
                toolchain: None,
            })
        };
        let mut w = self.go_mod_cache.write();
        Ok(Arc::clone(
            w.entry(go_mod_path).or_insert_with(|| Arc::clone(&data)),
        ))
    }

    /// What `roots` reach: the lib (if any) of each and those of all it
    /// imports, deps first, each once ([`PackageTable::libs`]).
    ///
    /// Each `get` does its own walk. The walk first makes sure that every package
    /// it reaches is listed. It lists a package that no walk has listed yet
    /// through this `get`'s executor, even if another walk is asking for it too,
    /// and goes on from the imports. So this `get` waits only for the engine, and
    /// only for what it asked the engine for itself: the engine can report a
    /// dependency cycle through any of it. Nothing here waits for another walk,
    /// and no lock is held across an await.
    ///
    /// A listing that another walk has read makes no call to the engine, not even
    /// to note the dependency. Within a request that `_golist` is built, so
    /// nothing it needs can be waiting for this `get`. In a long-lived process
    /// the listing may be stale, from an earlier request, while its `_golist`
    /// builds again. That is safe too. This `get` does not wait for it, and the
    /// `get` of `p:build_lib`, which the spec made here depends on, records its
    /// own edge to `p:_golist`. A listing that failed is not kept.
    ///
    /// A package that another walk is asking for is left for last, which saves
    /// engine calls. Whenever a listing of its own completes, this walk checks
    /// those packages again, and asks for each that no walk is asking for.
    ///
    /// Then one pass over the listings gives the libs, without hashing a path.
    async fn import_closure(
        &self,
        executor: &Arc<dyn ProviderExecutor>,
        roots: &[&str],
        vref: &VariantRef,
        module_root: &Path,
        go_mod: &GoModData,
    ) -> anyhow::Result<Vec<(String, Addr)>> {
        let packages = &*self.packages_in(vref, module_root);
        let walk = Walk {
            provider: self,
            executor,
            packages,
            vref,
            module_root,
            go_mod,
        };
        let roots = packages.ids(roots.iter().copied());
        // The packages this walk has reached, by id; those whose imports are
        // still to reach; those left to another walk, which was asking for them.
        let mut reached: Vec<bool> = Vec::new();
        let mut todo: Vec<PackageId> = roots.clone();
        let mut listings = FuturesUnordered::new();
        let mut later: Vec<PackageId> = Vec::new();
        loop {
            {
                let table = packages.0.read();
                loop {
                    while let Some(id) = todo.pop() {
                        if reached.len() <= id {
                            reached.resize(table.packages.len(), false);
                        }
                        let (Some(seen), Some(package)) =
                            (reached.get_mut(id), table.packages.get(id))
                        else {
                            continue;
                        };
                        if std::mem::replace(seen, true) {
                            continue;
                        }
                        match package.known() {
                            Known::Listed(listing) => todo.extend(&listing.imports),
                            Known::Asked => later.push(id),
                            Known::Nothing => listings.push(walk.list(id, package)),
                        }
                    }
                    // Go on from what the other walks listed meanwhile. Ask at
                    // once for each package that no walk is asking for: the walk
                    // it was left to failed or was dropped.
                    later.retain(|id| {
                        let Some(package) = table.packages.get(*id) else {
                            return false;
                        };
                        match package.known() {
                            Known::Listed(listing) => todo.extend(&listing.imports),
                            Known::Asked => return true,
                            Known::Nothing => listings.push(walk.list(*id, package)),
                        }
                        false
                    });
                    if !todo.is_empty() {
                        continue;
                    }
                    // This walk has no listing to wait for, and other walks are
                    // asking for all that is left. Ask for one of those too:
                    // a walk must not wait for another.
                    if listings.is_empty()
                        && let Some(id) = later.pop()
                        && let Some(package) = table.packages.get(id)
                    {
                        listings.push(walk.list(id, package));
                    }
                    break;
                }
            }
            let Some(listed) = listings.next().await else {
                break;
            };
            let id = listed?;
            if let Some(listing) = packages
                .0
                .read()
                .packages
                .get(id)
                .and_then(|p| p.listing.get())
            {
                todo.extend(&listing.imports);
            }
        }

        packages.0.read().libs(&roots)
    }

    /// What is known of the packages of one variant of one module.
    fn packages_in(&self, vref: &VariantRef, module_root: &Path) -> Arc<Packages> {
        let scope = ClosureScope {
            vref: vref.clone(),
            module_root: module_root.to_path_buf(),
        };
        if let Some(packages) = self.listed_packages.read().get(&scope) {
            return Arc::clone(packages);
        }
        Arc::clone(self.listed_packages.write().entry(scope).or_default())
    }

    /// Work out what [`Self::collect_libs`] caches under `key`.
    async fn resolve_libs(
        &self,
        executor: Arc<dyn ProviderExecutor>,
        key: &LibsKey,
    ) -> anyhow::Result<TransitiveDeps> {
        let LibsKey {
            imports: root_imports,
            extra: extra_imports,
            vref,
            module_root,
            transitive,
        } = key;
        let go_mod = self.load_go_mod(module_root)?;

        // Dedupe, so that an import in both `root_imports` and `extra_imports`
        // is resolved once. Sort, so that the order of the libs is
        // deterministic for every consumer of `TransitiveDeps.libs`. The
        // `go.compile` driver also sorts what it hashes.
        let mut imports: Vec<&str> = root_imports
            .iter()
            .chain(extra_imports)
            .map(String::as_str)
            .filter(|i| *i != "unsafe" && *i != "C")
            .collect();
        imports.sort_unstable();
        imports.dedup();

        if *transitive {
            let libs = self
                .import_closure(&executor, &imports, vref, module_root, &go_mod)
                .await?;
            return Ok(TransitiveDeps { libs });
        }

        let go_mod_requires = &go_mod.requires;
        let workspace_module_path = go_mod.module_path.as_str();

        let results = try_join_all(imports.into_iter().map(|ip| {
            self.resolve_import(
                Arc::clone(&executor),
                ip,
                vref,
                go_mod_requires,
                workspace_module_path,
                module_root,
                // `_sub` is dropped below, so do not pay to produce it (see
                // `resolve_import`).
                false,
            )
        }))
        .await?;

        let libs = results
            .into_iter()
            .filter_map(|(import_path, addr_opt, _sub)| addr_opt.map(|a| (import_path, a)))
            .collect();

        Ok(TransitiveDeps { libs })
    }

    /// Resolve one import path: returns `(import_path, Option<lib Addr>, sub_imports)`.
    ///
    /// `need_sub_imports` says whether the caller reads the third element. Only
    /// the transitive walk ([`Self::import_closure`]) does.
    ///
    /// For a **stdlib** import, the sub-imports are the only reason to read
    /// `_golist`: [`encode_stdlib`] makes the lib addr from the path alone. A
    /// read that nobody needs would cost an `executor.result()` per std package
    /// and importer, and a sandboxed `go list` when nothing is cached.
    ///
    /// For the other imports `_golist` is always read. It also says whether the
    /// package has buildable files, and so whether there is a dep at all (see the
    /// `NoGoFilesError` arm below). The read costs nothing extra, because the
    /// dep's own `build_lib` needs the same `_golist`.
    #[expect(
        clippy::too_many_arguments,
        reason = "all parameters are required, no natural grouping"
    )]
    async fn resolve_import(
        &self,
        executor: Arc<dyn ProviderExecutor>,
        import_path: &str,
        vref: &VariantRef,
        go_mod_requires: &[(String, String)],
        workspace_module_path: &str,
        module_root: &Path,
        need_sub_imports: bool,
    ) -> anyhow::Result<(String, Option<Addr>, Vec<String>)> {
        let is_workspace_module =
            !workspace_module_path.is_empty() && path_in_prefix(import_path, workspace_module_path);
        if !is_workspace_module && is_stdlib_import_path(import_path) {
            let addr = encode_stdlib(import_path, vref);
            if !need_sub_imports {
                return Ok((import_path.to_string(), Some(addr), vec![]));
            }
            let golist_addr = Addr::new(
                hmodel::htpkg::PkgBuf::from(format!("@heph/go/std/{}", import_path)),
                "_golist".to_string(),
                vref.listing().to_args(),
            );
            // Propagate golist errors. A closure with a package missing breaks
            // the link step later ("cannot find package errors (using
            // -importcfg)"), and that error does not show the user the cause.
            let sub_imports = self
                .read_golist_package(Arc::clone(&executor), &golist_addr)
                .await
                .map(|pkg| pkg.imports.clone())
                .with_context(|| format!("read _golist for stdlib {}", import_path))?;
            return Ok((import_path.to_string(), Some(addr), sub_imports));
        }

        let dep_addr = match self.resolve_import_to_addr(
            import_path,
            vref,
            module_root,
            is_workspace_module.then_some(workspace_module_path),
            go_mod_requires,
        ) {
            Some(a) => a,
            None => return Ok((import_path.to_string(), None, vec![])),
        };

        // The dep's `_golist`, in the ordinary tree for a debug build
        // (`VariantRef::listing`).
        let mut golist_args = dep_addr.args.clone();
        golist_args.remove(factors::DEBUG_ARG);
        let golist_addr = Addr::new(dep_addr.package.clone(), "_golist".to_string(), golist_args);

        let sub_imports = match self.read_golist_package(executor, &golist_addr).await {
            Ok(p) => p.imports.clone(),
            // The dep's directory has Go files, but build constraints exclude all
            // of them for these factors. Its `build_lib` resolves to `NotFound`
            // (see the `NoGoFilesError` arm in `handle_get`), so there is no lib
            // to link against. Drop the import, as for one that does not resolve
            // above, or the importer's `get_spec` would fail.
            Err(e) if downcast_chain_ref::<NoGoFilesError>(&e).is_some() => {
                return Ok((import_path.to_string(), None, vec![]));
            }
            Err(e) => {
                return Err(e).with_context(|| format!("read _golist for {}", import_path));
            }
        };

        Ok((import_path.to_string(), Some(dep_addr), sub_imports))
    }

    /// Resolve an import path to a heph `build_lib` Addr.
    ///
    /// `workspace_module` is the workspace module's path (from go.mod) when
    /// `import_path` lies in it, `None` otherwise. The caller makes that check.
    fn resolve_import_to_addr(
        &self,
        import_path: &str,
        vref: &VariantRef,
        module_root: &Path,
        workspace_module: Option<&str>,
        go_mod_requires: &[(String, String)],
    ) -> Option<Addr> {
        // First-party: in the workspace module. The path comes from go.mod, not
        // from the importer's module: a third-party importer's own module is not
        // the workspace's, and its packages must resolve as third-party.
        if let Some(workspace_module_path) = workspace_module {
            let rel_suffix = import_path
                .strip_prefix(workspace_module_path)
                .and_then(|s| s.strip_prefix('/'))
                .unwrap_or("");
            let module_rel = module_root
                .strip_prefix(&self.workspace_root)
                .unwrap_or(module_root);
            let src_dir = if rel_suffix.is_empty() {
                self.workspace_root.join(module_rel)
            } else {
                self.workspace_root.join(module_rel).join(rel_suffix)
            };
            return Some(encode_firstparty(&src_dir, &self.workspace_root, vref));
        }

        // Third-party: look up in go.mod requires
        if let Some((mod_path, version)) = find_module_for_import(import_path, go_mod_requires) {
            let subpath = import_path
                .strip_prefix(mod_path)
                .and_then(|s| s.strip_prefix('/'))
                .unwrap_or("");
            let base_pkg = module_root
                .strip_prefix(&self.workspace_root)
                .unwrap_or_else(|_| Path::new(""))
                .to_string_lossy();
            return Some(encode_thirdparty(
                mod_path, version, subpath, &base_pkg, vref,
            ));
        }

        None
    }
}

/// The packages a generated testmain.go imports, besides the package under
/// test: the roots of a testmain lib's direct libs, and part of a test link's.
/// `gen_testmain`'s `testmain_imports_are_in_the_importcfg` holds the
/// generator to it.
pub(crate) const TESTMAIN_IMPORTS: [&str; 6] = [
    "flag",
    "os",
    "reflect",
    "sync/atomic",
    "testing",
    "testing/internal/testdeps",
];

fn build_testmain_spec(
    addr: Addr,
    golist_addr: &Addr,
    test_file_addrs: &[String],
    xtest_file_addrs: &[String],
) -> hplugin::provider::TargetSpec {
    use hcore::htvalue::Value;
    use std::collections::HashMap;

    let golist_dep = format!("{}|pkg", golist_addr.format());

    let mut deps_map: HashMap<String, Value> = HashMap::new();
    deps_map.insert(
        "golist".to_string(),
        Value::List(vec![Value::String(golist_dep)]),
    );
    if !test_file_addrs.is_empty() {
        deps_map.insert(
            "test".to_string(),
            Value::List(
                test_file_addrs
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect(),
            ),
        );
    }
    if !xtest_file_addrs.is_empty() {
        deps_map.insert(
            "xtest".to_string(),
            Value::List(
                xtest_file_addrs
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect(),
            ),
        );
    }

    // Tell the `go.testmain` driver which files to analyze. Without `mode` it
    // analyzes both the test_go_files and the xtest_go_files of the golist. The
    // two test binaries are separate, so the xtest one would then open internal
    // test files that are not staged ("No such file or directory").
    let mode = if !test_file_addrs.is_empty() && !xtest_file_addrs.is_empty() {
        "both"
    } else if !xtest_file_addrs.is_empty() {
        "xtest"
    } else {
        "internal"
    };

    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert("deps".to_string(), Value::Map(deps_map));
    config.insert("mode".to_string(), Value::String(mode.to_string()));
    config.insert(
        "out".to_string(),
        Value::Map(HashMap::from([(
            "go".to_string(),
            Value::List(vec![Value::String("testmain.go".to_string())]),
        )])),
    );

    hplugin::provider::TargetSpec {
        addr,
        driver: "go.testmain".to_string(),
        config,
        ..Default::default()
    }
}

use hplugin::provider::{ProbeRequest, ProbeResponse};

#[cfg(test)]
mod tests {
    /// Every entrypoint family, the bench ones included, is a known test target
    /// name, so `test.skip` applies to it and `get` reaches it. It is also a
    /// runnable name, so `list` lists it only for the host.
    #[test]
    fn ide_families_are_test_target_names() {
        for name in super::target_attached::FAMILY_NAMES {
            assert!(super::TEST_TARGET_NAMES.contains(name), "{name}");
            assert!(super::is_known_go_target_name(name), "{name}");
            assert!(super::is_run_test_target_name(name), "{name}");
        }
    }

    /// The runtime every test gives its provider, plain `#[test]`s included. The
    /// provider's memoizers spawn on it, so it lives as long as the process.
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
    use crate::plugingo::factors::Factors;
    use crate::plugingo::pkg_analysis::run_go_list;
    use anyhow::Context;
    use futures::future::BoxFuture;
    use hcore::hartifactcontent::{Content, WalkEntry, WalkEntryKind};
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htpkg::PkgBuf;
    use hplugin::eresult::{ArtifactMeta, EResult};
    use hplugin::provider::{GetError, GetRequest, Provider as ProviderTrait};
    use std::collections::HashMap;
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn build_addr_ctx() -> FnCallContext<'static> {
        FnCallContext {
            pkg: "",
            root: std::path::Path::new("/"),
        }
    }

    /// A workspace with a nested module: `svc/go.mod` alongside the root one.
    fn two_module_workspace() -> tempfile::TempDir {
        let d = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            d.path().join("go.mod"),
            "module example.com/root\ngo 1.22\n",
        )
        .expect("root go.mod");
        std::fs::create_dir_all(d.path().join("svc")).expect("mkdir svc");
        std::fs::write(
            d.path().join("svc").join("go.mod"),
            "module example.com/svc\ngo 1.22\n",
        )
        .expect("svc go.mod");
        std::fs::create_dir_all(d.path().join("lib")).expect("mkdir lib");
        d
    }

    /// No root of its own: the function reads the one in its call context.
    fn gocache_fn() -> GocacheAddrFn {
        GocacheAddrFn {
            default_gotool: "1.27.0".to_string(),
        }
    }

    async fn gocache_addr_at(root: &std::path::Path, pkg: &str) -> String {
        let ctx = FnCallContext { pkg, root };
        let mut named = HashMap::new();
        named.insert("goos".to_string(), Value::String("linux".into()));
        named.insert("goarch".to_string(), Value::String("amd64".into()));
        match gocache_fn()
            .call(
                &ctx,
                FnArgs {
                    positional: vec![],
                    named,
                },
            )
            .await
            .expect("gocache_addr")
            .into_value_only()
            .expect("gocache_addr declares nothing")
        {
            Value::String(s) => s,
            other => panic!("expected a string, got {other:?}"),
        }
    }

    /// The cache is that of the module of the *calling BUILD file*, so a target
    /// in a nested module does not get the root's.
    #[tokio::test]
    async fn test_gocache_addr_follows_the_callers_module() {
        let d = two_module_workspace();
        let root_pkg = gocache_addr_at(d.path(), "lib").await;
        let nested = gocache_addr_at(d.path(), "svc").await;

        assert_ne!(root_pkg, nested, "two modules must not share a GOCACHE");
        assert!(nested.contains("mod=svc"), "{nested}");
        // The root module carries no `mod=` at all.
        assert!(!root_pkg.contains("mod="), "{root_pkg}");
        assert!(
            root_pkg.starts_with("//@heph/go/gocache:cache@"),
            "{root_pkg}"
        );
    }

    /// Two packages *in the same module* must get one cache: sharing it is what
    /// the function is for.
    #[tokio::test]
    async fn test_gocache_addr_is_one_cache_per_module_not_per_package() {
        let d = two_module_workspace();
        std::fs::create_dir_all(d.path().join("svc").join("inner")).expect("mkdir");
        assert_eq!(
            gocache_addr_at(d.path(), "svc").await,
            gocache_addr_at(d.path(), "svc/inner").await,
        );
    }

    /// `gotool` defaults to the plugin's configured toolchain, so a call without
    /// it names the cache that the generated Go targets use. Any other default
    /// would name a cache that nothing else writes.
    #[tokio::test]
    async fn test_gocache_addr_defaults_to_the_configured_toolchain() {
        let d = two_module_workspace();
        assert!(
            gocache_addr_at(d.path(), "lib").await.contains("go=1.27.0"),
            "must default to the plugin's `gotool`"
        );
    }

    #[tokio::test]
    async fn test_build_addr_basic() {
        let args = FnArgs {
            positional: vec![
                Value::String("mylib".into()),
                Value::String("release".into()),
            ],
            named: HashMap::new(),
        };
        let v = BuildAddrFn
            .call(&build_addr_ctx(), args)
            .await
            .unwrap()
            .into_value_only()
            .unwrap();
        assert_eq!(v, Value::String("//mylib:build@v=release".into()));
    }

    #[tokio::test]
    async fn test_build_addr_named_args() {
        let mut named = HashMap::new();
        named.insert("pkg".to_string(), Value::String("mylib".into()));
        named.insert("variant".to_string(), Value::String("release".into()));
        let args = FnArgs {
            positional: vec![],
            named,
        };
        let v = BuildAddrFn
            .call(&build_addr_ctx(), args)
            .await
            .unwrap()
            .into_value_only()
            .unwrap();
        assert_eq!(v, Value::String("//mylib:build@v=release".into()));
    }

    // Without `variant`, the function returns the bare `build` addr (no `@v`).
    // The provider serves it as a `group` of the variant that matches the host.
    #[tokio::test]
    async fn test_build_addr_without_variant_returns_magic_addr() {
        let args = FnArgs {
            positional: vec![Value::String("mylib".into())],
            named: HashMap::new(),
        };
        let v = BuildAddrFn
            .call(&build_addr_ctx(), args)
            .await
            .unwrap()
            .into_value_only()
            .unwrap();
        assert_eq!(v, Value::String("//mylib:build".into()));
    }

    // An explicit empty variant is treated the same as omitting it.
    #[tokio::test]
    async fn test_build_addr_empty_variant_returns_magic_addr() {
        let args = FnArgs {
            positional: vec![Value::String("mylib".into()), Value::String("".into())],
            named: HashMap::new(),
        };
        let v = BuildAddrFn
            .call(&build_addr_ctx(), args)
            .await
            .unwrap()
            .into_value_only()
            .unwrap();
        assert_eq!(v, Value::String("//mylib:build".into()));
    }

    #[tokio::test]
    async fn test_build_addr_dot_slash_relative_to_caller_pkg() {
        let ctx = FnCallContext {
            pkg: "foo",
            root: std::path::Path::new("/"),
        };
        let args = FnArgs {
            positional: vec![Value::String("./cmd".into())],
            named: HashMap::new(),
        };
        let v = BuildAddrFn
            .call(&ctx, args)
            .await
            .unwrap()
            .into_value_only()
            .unwrap();
        assert_eq!(v, Value::String("//foo/cmd:build".into()));
    }

    #[tokio::test]
    async fn test_build_addr_dot_dot_slash_relative_to_caller_pkg() {
        let ctx = FnCallContext {
            pkg: "foo/bar",
            root: std::path::Path::new("/"),
        };
        let args = FnArgs {
            positional: vec![Value::String("../cmd".into())],
            named: HashMap::new(),
        };
        let v = BuildAddrFn
            .call(&ctx, args)
            .await
            .unwrap()
            .into_value_only()
            .unwrap();
        assert_eq!(v, Value::String("//foo/cmd:build".into()));
    }

    #[tokio::test]
    async fn test_build_addr_relative_escaping_root_errors() {
        let ctx = FnCallContext {
            pkg: "foo",
            root: std::path::Path::new("/"),
        };
        let args = FnArgs {
            positional: vec![Value::String("../../escape".into())],
            named: HashMap::new(),
        };
        let err = BuildAddrFn.call(&ctx, args).await.unwrap_err();
        assert!(err.to_string().contains("escape"), "{err}");
    }

    fn go_available() -> bool {
        std::process::Command::new("go")
            .arg("version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// A dev machine without Go skips the test. Under `CI`, a missing `go` is a
    /// failure: every test behind `require_go!` would pass without running, and
    /// the job would look the same as one that ran them.
    fn no_go_or_panic() {
        assert!(
            std::env::var_os("CI").is_none(),
            "go is not on PATH, so this test would silently skip. In CI that is \
             a broken job, not a skip: the devenv shell provides `pkgs.go` (see \
             devenv.nix), so reaching this means the test is not running inside it."
        );
        eprintln!("skipping: go not in PATH");
    }

    macro_rules! require_go {
        () => {
            if !go_available() {
                no_go_or_panic();
                return;
            }
        };
    }

    /// The test executor's stdlib listings are served from the on-disk cache
    /// once listed, keyed so another platform or tag set never shares an entry.
    #[tokio::test]
    async fn stdlib_go_list_is_served_from_the_cache_and_keyed_on_factors() {
        use crate::plugingo::pkg_analysis::{
            go_list_stdout, run_go_list_stdlib_cached, stdlib_cache,
        };
        require_go!();
        // A tag set no other test uses, so this test owns its entries.
        let factors = Factors {
            goos: current_goos(),
            goarch: current_goarch(),
            build_tags: vec!["heph_stdlib_cache_test".to_string()],
            ..Default::default()
        };
        let entry = stdlib_cache::entry("errors", &factors).expect("cache available");
        drop(std::fs::remove_file(&entry));
        let dir = hcore::fsutil::tempdir().expect("tempdir");

        let listed = run_go_list_stdlib_cached("errors", &factors, dir.path())
            .await
            .expect("list errors");
        assert!(listed.contains_key("errors"), "{:?}", listed.keys());
        assert!(entry.exists(), "the listing was not cached at {entry:?}");

        // Swap another package's listing into the entry: reading it back
        // proves the second call never ran `go list`.
        let other = go_list_stdout("unicode/utf8", &factors, dir.path())
            .await
            .expect("list unicode/utf8");
        std::fs::write(&entry, other).expect("overwrite entry");
        let cached = run_go_list_stdlib_cached("errors", &factors, dir.path())
            .await
            .expect("cached errors");
        assert!(cached.contains_key("unicode/utf8"), "{:?}", cached.keys());
        std::fs::remove_file(&entry).expect("remove entry");

        let other_arch = Factors {
            goarch: if factors.goarch == "arm64" {
                "amd64"
            } else {
                "arm64"
            }
            .to_string(),
            ..factors.clone()
        };
        let no_tags = Factors {
            build_tags: vec![],
            ..factors.clone()
        };
        for key in [
            stdlib_cache::entry("errors", &other_arch),
            stdlib_cache::entry("errors", &no_tags),
            stdlib_cache::entry("io", &factors),
        ] {
            assert_ne!(key.as_ref(), Some(&entry));
        }
    }

    // --- Test executor that resolves _golist by running go list directly ---

    struct GoListTestExecutor {
        workspace_root: PathBuf,
        /// Source map applied when generating `package_addrs.bin`.
        source_map: HashMap<String, String>,
        /// The variant declarations this workspace has. Served from
        /// `states_under`, and used to turn an addr's `v` into the `GOOS`/`GOARCH`
        /// the mocked `go list` runs under. So a `_golist` sees a different file
        /// set per variant, as it does in production.
        states: Vec<State>,
    }

    struct BinaryArtifact {
        path: PathBuf,
        bytes: Vec<u8>,
        hashout: String,
    }

    impl Content for BinaryArtifact {
        fn reader(&self) -> anyhow::Result<Box<dyn io::Read>> {
            Ok(Box::new(io::Cursor::new(self.bytes.clone())))
        }

        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            let entry = WalkEntry {
                path: self.path.clone(),
                kind: WalkEntryKind::File {
                    size: self.bytes.len() as u64,
                    data: Box::new(io::Cursor::new(self.bytes.clone())),
                    x: false,
                },
            };
            Ok(Box::new(std::iter::once(Ok(entry))))
        }

        fn hashout(&self) -> anyhow::Result<String> {
            Ok(self.hashout.clone())
        }
    }

    impl ProviderExecutor for GoListTestExecutor {
        // The test fixtures are workspaces of one module (go.mod at the root) and
        // declare all their variants at the root. So only the root prefix has
        // states.
        fn states_under<'a>(
            &'a self,
            prefix: &'a hmodel::htpkg::PkgBuf,
        ) -> BoxFuture<'a, anyhow::Result<Vec<hplugin::provider::State>>> {
            let states = if prefix.as_str().is_empty() {
                self.states.clone()
            } else {
                vec![]
            };
            Box::pin(async move { Ok(states) })
        }

        fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
            Box::pin(async move {
                if addr.name != "_golist" {
                    anyhow::bail!(
                        "GoListTestExecutor: only handles _golist, got: {}",
                        addr.format()
                    );
                }
                // A debug build uses the ordinary `_golist` targets
                // (`VariantRef::listing`). With `_golist` targets of its own, it
                // would run `go list` a second time for every package it reaches.
                anyhow::ensure!(
                    !addr.args.contains_key(factors::DEBUG_ARG),
                    "GoListTestExecutor: a `_golist` in the debug tree: {}",
                    addr.format()
                );

                // Resolve the addr's variant against the declared states, so the
                // mocked `go list` runs with that variant's `GOOS`/`GOARCH`. An
                // addr with no `v`, or with a name that this workspace does not
                // declare, gets the host's factors.
                let factors = addr
                    .args
                    .get("v")
                    .and_then(|name| variant::resolve_ancestry(name, &self.states, "").ok())
                    .map_or_else(
                        || Factors {
                            goos: current_goos(),
                            goarch: current_goarch(),
                            ..Default::default()
                        },
                        |(f, _)| f,
                    );
                let kind = GoPkgResolver::new(self.workspace_root.clone())
                    .decode(&addr.package)
                    .ok_or_else(|| anyhow::anyhow!("unknown package: {}", addr.package))?;

                let (import_path, run_dir) = match &*kind {
                    GoPackageKind::FirstParty {
                        import_path,
                        module_root,
                        ..
                    } => (import_path.clone(), module_root.clone()),
                    GoPackageKind::ThirdParty {
                        module,
                        subpath,
                        module_root,
                        ..
                    } => {
                        let ip = if subpath.is_empty() {
                            module.clone()
                        } else {
                            format!("{}/{}", module, subpath)
                        };
                        (ip, module_root.clone())
                    }
                    GoPackageKind::Stdlib { import_path } => {
                        // Stdlib packages don't need a module root; run go list from workspace.
                        (import_path.clone(), self.workspace_root.clone())
                    }
                };

                // Run go list (no -deps) for just this package
                let packages = if matches!(&*kind, GoPackageKind::Stdlib { .. }) {
                    crate::plugingo::pkg_analysis::run_go_list_stdlib_cached(
                        &import_path,
                        &factors,
                        &run_dir,
                    )
                    .await?
                } else {
                    run_go_list(&import_path, &factors, &run_dir).await?
                };
                // `-test` returns multiple variants; pick the canonical entry whose
                // ImportPath matches the request.
                let pkg = packages.get(&import_path).cloned().ok_or_else(|| {
                    anyhow::anyhow!("go list returned no entry for {}", import_path)
                })?;
                let pkg_bin = crate::plugingo::pkg_analysis::encode_go_package(&pkg)
                    .context("encode package.bin")?;

                // Mirror the real driver: also emit package_addrs.bin so the provider
                // can resolve per-file addrs without re-running the driver.
                let addrs = crate::plugingo::pkg_analysis::resolve_package_addrs(
                    &pkg,
                    addr.package.as_str(),
                    &self.source_map,
                    None,
                );
                let addrs_bin = crate::plugingo::pkg_analysis::encode_package_addrs(&addrs)
                    .context("encode package_addrs.bin")?;

                let artifacts: Vec<Arc<dyn Content>> = vec![
                    Arc::new(BinaryArtifact {
                        path: PathBuf::from("package.bin"),
                        bytes: pkg_bin,
                        hashout: "test_hashout".to_string(),
                    }) as Arc<dyn Content>,
                    Arc::new(BinaryArtifact {
                        path: PathBuf::from("package_addrs.bin"),
                        bytes: addrs_bin,
                        hashout: "test_hashout_addrs".to_string(),
                    }) as Arc<dyn Content>,
                ];

                Ok(Arc::new(EResult {
                    artifacts_meta: artifacts
                        .iter()
                        .map(|_| ArtifactMeta::opaque("test_hashout"))
                        .collect(),
                    artifacts,
                    support_artifacts: vec![],
                }))
            })
        }

        fn query<'a>(
            &'a self,
            _m: &'a hmodel::htmatcher::Matcher,
            _extra_skip: &'a [String],
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
            Box::pin(async { Ok(vec![]) })
        }
    }

    fn test_executor(workspace_root: &std::path::Path) -> Arc<dyn ProviderExecutor> {
        Arc::new(GoListTestExecutor {
            workspace_root: workspace_root.to_path_buf(),
            source_map: HashMap::new(),
            states: vec![host_variant_state()],
        })
    }

    /// Copy a testdata fixture directory to a fresh tempdir sandbox.
    fn copy_fixture(name: &str) -> tempfile::TempDir {
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/plugingo/testdata")
            .join(name);
        let tmp = tempfile::tempdir().unwrap();
        copy_dir_all(&src, tmp.path()).unwrap();
        tmp
    }

    fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            if ty.is_dir() {
                copy_dir_all(&entry.path(), &dst.join(entry.file_name()))?;
            } else {
                std::fs::copy(entry.path(), dst.join(entry.file_name()))?;
            }
        }
        Ok(())
    }

    /// Build a fully-resolved internal addr carrying the default test variant
    /// (`host`, defined at the root by [`host_variant_state`]).
    fn make_addr(package: &str, name: &str) -> Addr {
        Addr::new(
            PkgBuf::from(package),
            name.to_string(),
            VariantRef::new("host", "").to_args(),
        )
    }

    /// Addr with no variant args, for the variant-free targets
    /// (`format`/`format-check`, `download`, `_go_mod`).
    fn make_bare_addr(package: &str, name: &str) -> Addr {
        Addr::new(PkgBuf::from(package), name.to_string(), Default::default())
    }

    /// A root `provider_state(provider="go", variants={"host": {goos, goarch}})`
    /// defining the default `host` variant every test target resolves against.
    fn host_variant_state() -> State {
        let variant = Value::Map(HashMap::from([
            ("goos".to_string(), Value::String(current_goos())),
            ("goarch".to_string(), Value::String(current_goarch())),
        ]));
        State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: HashMap::from([(
                "variants".to_string(),
                Value::Map(HashMap::from([("host".to_string(), variant)])),
            )]),
        }
    }

    /// Write a minimal `.golangci.yml` at a fixture's module root. Only a module
    /// that has one there has lint and format targets.
    fn enable_golangci(root: &Path) {
        std::fs::write(
            root.join(".golangci.yml"),
            "linters:\n  default: standard\n",
        )
        .unwrap();
    }

    /// A provider whose `govet` option is `addr`.
    fn provider_with_govet(root: PathBuf, addr: &str) -> Provider {
        Provider::with_config(
            root,
            Config {
                govet: addr.to_string(),
                ..Default::default()
            },
            test_runtime(),
        )
        .expect("build provider")
    }

    /// A `govet` build addr gets the *host's* factors: the tool runs on the host,
    /// whatever platform the analyzed code targets.
    #[test]
    fn test_govet_tool_addr_source_build_gets_host_factors() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let p = provider_with_govet(tmp.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let addr = p.inner.govet_tool_addr().expect("resolve govet addr");
        assert_eq!(addr.package.as_str(), GOVET_TOOL_PKG);
        assert_eq!(addr.name, "build");
        assert_eq!(addr.args.get("goos"), Some(&current_goos()));
        assert_eq!(addr.args.get("goarch"), Some(&current_goarch()));
    }

    #[test]
    fn test_govet_tool_addr_defaults_to_the_plugins_own() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let p = Provider::new(tmp.path().to_path_buf(), test_runtime()).expect("provider");
        let addr = p.inner.govet_tool_addr().expect("resolve govet addr");
        // No platform: the asset's variant is heph's to select.
        assert_eq!(addr.format(), govet::default_addr());
    }

    /// Explicit args win over the host's factors, e.g. to pin a linux binary.
    #[test]
    fn test_govet_tool_addr_keeps_explicit_args() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let p = provider_with_govet(
            tmp.path().to_path_buf(),
            "//tools/heph-govet:build@goos=linux,goarch=amd64",
        );
        let addr = p.inner.govet_tool_addr().expect("resolve govet addr");
        assert_eq!(addr.args.get("goos"), Some(&"linux".to_string()));
        assert_eq!(addr.args.get("goarch"), Some(&"amd64".to_string()));
    }

    #[test]
    fn test_govet_tool_addr_rejects_a_non_addr() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let p = provider_with_govet(tmp.path().to_path_buf(), "source");
        let err = p.inner.govet_tool_addr().expect_err("not an addr");
        assert!(
            format!("{err:#}").contains("must be a target addr"),
            "got: {err:#}"
        );
    }

    /// The `dlv` option is one the provider accepts, and an address that is
    /// not absolute is refused when the provider is built, from the config
    /// yaml and from a programmatic `Config` alike.
    #[test]
    fn test_dlv_option_is_accepted_and_checked_at_load() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let load = |dlv: &str| {
            let mut opts = hplugin::config::Options::new();
            for (k, v) in [("gotool", "host"), ("dlv", dlv)] {
                opts.insert(k.to_string(), serde_yaml::Value::String(v.to_string()));
            }
            Provider::from_options(
                tmp.path().to_path_buf(),
                &WalkIgnore::default(),
                &opts,
                Arc::new(CachedWalker::disabled()),
            )
        };
        let p = load("//tools:dlv").expect("a target address loads");
        assert_eq!(p.inner.dlv.as_deref(), Some("//tools:dlv"));
        assert_eq!(load("").expect("empty loads").inner.dlv, None);
        let err = load("tools:dlv").err().expect("refused").to_string();
        assert!(err.contains("`dlv`"), "{err}");

        let err = Provider::with_config(
            tmp.path().to_path_buf(),
            Config {
                dlv: Some("dlv".to_string()),
                ..Default::default()
            },
            test_runtime(),
        )
        .err()
        .expect("refused")
        .to_string();
        assert!(err.contains("`dlv`"), "{err}");
    }

    #[test]
    fn collect_go_packages_respects_skip() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("go.mod"), "module example.com/x\n").unwrap();
        // root/heph-home is skipped as a directory. Its name has no dot, or the
        // rule for dotted names would skip it too. root/internal is skipped by a
        // glob, and root/src is kept.
        let home = root.join("heph-home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(root.join("internal")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        // Always skipped: names that start with a dot or an underscore, and Go's
        // `vendor` and `testdata` directories.
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        std::fs::create_dir_all(root.join("_ignored")).unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::create_dir_all(root.join("testdata")).unwrap();

        let skip = Ignore::new(&[home.clone()], &["internal".to_string()]).unwrap();
        let walker = CachedWalker::disabled();
        let mut out = Vec::new();
        let pkgs = GoPkgResolver::new(root.to_path_buf());
        collect_go_packages(&walker, root, &pkgs, false, &skip, &mut out);
        let pkgs: Vec<String> = out
            .into_iter()
            .map(|r| r.unwrap().pkg.to_string())
            .collect();

        assert!(pkgs.contains(&"".to_string()));
        assert!(pkgs.contains(&"src".to_string()));
        assert!(
            !pkgs.contains(&"heph-home".to_string()),
            "core dir not pruned"
        );
        assert!(!pkgs.contains(&"internal".to_string()), "glob not pruned");
        for pruned in [".hidden", "_ignored", "vendor", "testdata"] {
            assert!(
                !pkgs.contains(&pruned.to_string()),
                "built-in prune rule dropped: {pruned}"
            );
        }
    }

    /// A provider of `with_dep` and of a module `nested` in it. heph's walks
    /// leave out `lib`, by its path, and `workspace`; the plugin's own `skip`
    /// is `own`.
    fn provider_skipping(root: &Path, workspace: &[&str], own: &[&str]) -> Provider {
        std::fs::create_dir_all(root.join("nested/deep")).unwrap();
        std::fs::write(root.join("nested/go.mod"), "module example.com/nested\n").unwrap();
        enable_golangci(root);
        let globs = |of: &[&str]| of.iter().map(|g| (*g).to_owned()).collect::<Vec<_>>();
        let mut opts = opts_with(&[("govet", GOVET_SOURCE_ADDR)]);
        opts.insert("skip".to_owned(), globs(own).into());
        let mut walks = WalkIgnore::default();
        walks.dirs = vec![root.join("lib")];
        walks.globs = globs(workspace);
        Provider::from_options(
            root.to_path_buf(),
            &walks,
            &opts,
            Arc::new(CachedWalker::disabled()),
        )
        .expect("provider")
    }

    /// Whether each target resolves: `true` is what an importer needs.
    const IN_SKIPPED: &[(&str, &str, bool)] = &[
        ("cmd", "_golist", true),
        ("cmd", "build_lib", true),
        ("cmd", "_lint-analyze", true),
        ("lib", "_golist", true),
        ("lib", "build_lib", true),
        ("nested", "_go_mod", true),
        ("cmd", "build", false),
        ("cmd", "lint-check", false),
        ("cmd", "format", false),
        ("cmd", "format-check", false),
        ("lib", "lint-check", false),
    ];

    async fn resolves(p: &Provider, package: &str, name: &str) -> bool {
        let bare = VARIANT_FREE_TARGET_NAMES.contains(&name)
            || VARIANT_AGGREGATE_TARGET_NAMES.contains(&name)
            || name == "_go_mod";
        let addr = if bare {
            make_bare_addr(package, name)
        } else {
            make_addr(package, name)
        };
        match provider_get(p, addr).await {
            Ok(_) => true,
            Err(GetError::NotFound) => false,
            Err(GetError::Other(err)) => panic!("//{package}:{name}: {err:#}"),
        }
    }

    #[tokio::test]
    async fn fs_skip_leaves_what_an_importer_needs() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let skipping = provider_skipping(sandbox.path(), &["cmd/**", "nested"], &[]);
        let all = Provider::with_config(
            sandbox.path().to_path_buf(),
            Config {
                govet: GOVET_SOURCE_ADDR.to_owned(),
                ..Default::default()
            },
            test_runtime(),
        )
        .expect("provider");
        for &(package, name, imported) in IN_SKIPPED {
            assert!(
                resolves(&all, package, name).await,
                "//{package}:{name} without a skip"
            );
            assert_eq!(
                resolves(&skipping, package, name).await,
                imported,
                "//{package}:{name}"
            );
        }
        // Where the module does not lint, an importer reads these facts.
        std::fs::remove_file(sandbox.path().join(".golangci.yml")).unwrap();
        assert!(resolves(&skipping, "lib", "_lint-facts").await);
    }

    /// Whether or not heph skips the folder as well.
    #[tokio::test]
    async fn the_own_skip_leaves_nothing() {
        require_go!();
        for workspace in [&[][..], &["cmd/**", "nested"]] {
            let sandbox = copy_fixture("with_dep");
            let own = ["cmd/**", "nested", "lib"];
            let p = provider_skipping(sandbox.path(), workspace, &own);
            for &(package, name, _) in IN_SKIPPED {
                assert!(
                    !resolves(&p, package, name).await,
                    "//{package}:{name}, {workspace:?}"
                );
            }
        }
    }

    /// heph says what its own directories are called, and the plugin knows no
    /// other name for them.
    #[tokio::test]
    async fn the_directories_hephs_prefixes_name_are_skipped_and_no_others() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("go.mod"), "module example.com/x\n").expect("write");
        for dir in ["heph-out3/in", "a/heph-out", "a/kept", ".heph3"] {
            std::fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        for with_dirs in [false, true] {
            let mut walks = WalkIgnore::default();
            walks.dir_prefixes = vec!["heph-out".to_owned()];
            if with_dirs {
                walks.dirs = vec![root.join("elsewhere")];
            }
            let walker = Arc::new(CachedWalker::disabled());
            let p = Provider::from_options(root.to_path_buf(), &walks, &opts_with(&[]), walker)
                .expect("provider");
            for (prefix, want) in [
                ("", &["", "a", "a/kept"][..]),
                ("heph-out3", &[]),
                ("heph-out3/in", &[]),
                (".heph3", &[".heph3"]),
            ] {
                let req = ListPackagesRequest {
                    prefix: PkgBuf::from(prefix),
                };
                let token = StdCancellationToken::new();
                let listed = p.list_packages(req, &token).await.expect("list");
                let mut listed: Vec<_> = listed
                    .map(|p| p.expect("a package").pkg.to_string())
                    .collect();
                listed.sort_unstable();
                assert_eq!(listed, want, "{prefix:?}, {with_dirs}");
            }
        }
    }

    #[tokio::test]
    async fn a_skipped_folder_lists_no_packages_from_within() {
        let sandbox = copy_fixture("with_dep");
        let skips: [(&[&str], &[&str]); 2] =
            [(&["cmd/**", "nested"], &[]), (&[], &["cmd", "nested/**"])];
        for (workspace, own) in skips {
            let p = provider_skipping(sandbox.path(), workspace, own);
            for (prefix, found) in [
                ("", &[""][..]),
                ("cmd", &[]),
                ("lib", &[]),
                ("nested", &[]),
                ("nested/deep", &[]),
                ("no/such", &[]),
            ] {
                let req = ListPackagesRequest {
                    prefix: PkgBuf::from(prefix),
                };
                let token = StdCancellationToken::new();
                let listed = p.list_packages(req, &token).await.expect("list");
                let listed: Vec<String> = listed.map(|r| r.unwrap().pkg.to_string()).collect();
                assert_eq!(listed, found, "`{prefix}`, {workspace:?}, {own:?}");
            }
        }
    }

    #[test]
    fn collect_go_packages_through_enabled_walker_matches_uncached() {
        // The package walk reads each directory through the shared CachedWalker,
        // which caches the `readdir` by directory mtime. An enabled walker must
        // give the same packages as an uncached walk.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("go.mod"), "module example.com/x\n").unwrap();
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        std::fs::create_dir_all(root.join("c")).unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();

        let skip = Ignore::default();
        let to_pkgs = |v: Vec<anyhow::Result<ListPackageResponse>>| {
            let mut s: Vec<String> = v.into_iter().map(|r| r.unwrap().pkg.to_string()).collect();
            s.sort();
            s
        };

        let pkgs = GoPkgResolver::new(root.to_path_buf());
        let mut uncached = Vec::new();
        collect_go_packages(
            &CachedWalker::disabled(),
            root,
            &pkgs,
            false,
            &skip,
            &mut uncached,
        );

        let dbdir = tempfile::tempdir().unwrap();
        let walker = CachedWalker::open(&dbdir.path().join("fswalk.db"));
        let mut cached = Vec::new();
        collect_go_packages(&walker, root, &pkgs, false, &skip, &mut cached);
        // The second walk is served from the walker's cache.
        let mut cached2 = Vec::new();
        collect_go_packages(&walker, root, &pkgs, false, &skip, &mut cached2);

        let expected = to_pkgs(uncached);
        assert!(expected.contains(&"a".to_string()));
        assert!(expected.contains(&"a/b".to_string()));
        assert!(!expected.iter().any(|p| p == "vendor"));
        assert_eq!(expected, to_pkgs(cached));
        assert_eq!(expected, to_pkgs(cached2));
    }

    /// The libs `roots` reach in `graph`, each package listed with a lib
    /// unless named in `no_lib`.
    fn libs_in(
        graph: &[(&str, &[&str])],
        no_lib: &[&str],
        roots: &[&str],
    ) -> anyhow::Result<Vec<String>> {
        let mut table = PackageTable::default();
        for (path, imports) in graph {
            let id = table.id(path);
            let listing = Listing {
                lib: (!no_lib.contains(path)).then(|| make_addr(path, "build_lib")),
                imports: imports.iter().map(|i| table.id(i)).collect(),
            };
            table.packages[id].listing.get_or_init(|| listing);
        }
        let roots: Vec<PackageId> = roots.iter().map(|r| table.id(r)).collect();
        let libs = table.libs(&roots)?;
        // Each path with its own lib.
        Ok(libs
            .into_iter()
            .map(|(path, lib)| {
                if lib == make_addr(&path, "build_lib") {
                    path
                } else {
                    format!("{path} with {lib}")
                }
            })
            .collect())
    }

    /// The imports of a package come before it, in import order. A package that
    /// several others import comes once, where the walk first meets it. The order
    /// is a function of the listings alone, so a spec is the same on every run.
    /// The drivers also sort what they hash.
    #[test]
    fn libs_come_deps_first_each_once_in_import_order() {
        // Diamond: top → {left, right}; left → shared; right → shared.
        let diamond: &[(&str, &[&str])] = &[
            ("top", &["left", "right"]),
            ("left", &["shared"]),
            ("right", &["shared"]),
            ("shared", &[]),
        ];
        assert_eq!(
            libs_in(diamond, &[], &["top"]).expect("libs"),
            ["shared", "left", "right", "top"]
        );
        // Several roots, as `resolve_libs` passes a package's imports: what
        // an earlier root reached is not repeated.
        assert_eq!(
            libs_in(diamond, &[], &["right", "left", "right"]).expect("libs"),
            ["shared", "right", "left"]
        );
        // A later import that an earlier one reaches.
        assert_eq!(
            libs_in(
                &[
                    ("top", &["l", "r"]),
                    ("l", &["base"]),
                    ("r", &["base", "l"]),
                    ("base", &[]),
                ],
                &[],
                &["top"]
            )
            .expect("libs"),
            ["base", "l", "r", "top"]
        );
        // A package with no lib to link still brings what it imports.
        assert_eq!(
            libs_in(diamond, &["left"], &["top"]).expect("libs"),
            ["shared", "right", "top"]
        );
    }

    /// The same libs, in the same order, as composing closures package by
    /// package: for one root and for several, over a sparse and a dense graph
    /// with shared and repeated imports, and packages without a lib.
    #[test]
    fn libs_match_composing_closures_package_by_package() {
        /// `lists` one after the other, each lib where it first is.
        fn merged(lists: impl IntoIterator<Item = Vec<String>>) -> Vec<String> {
            let mut libs: Vec<String> = Vec::new();
            for lib in lists.into_iter().flatten() {
                if !libs.contains(&lib) {
                    libs.push(lib);
                }
            }
            libs
        }
        fn composed(
            graph: &[(String, Vec<String>)],
            no_lib: &[&str],
            path: &str,
            memo: &mut HashMap<String, Vec<String>>,
        ) -> Vec<String> {
            if let Some(done) = memo.get(path) {
                return done.clone();
            }
            let (_, imports) = graph.iter().find(|(p, _)| p == path).expect("package");
            let imported: Vec<Vec<String>> = imports
                .iter()
                .map(|import| composed(graph, no_lib, import, memo))
                .collect();
            let mut libs = merged(imported);
            if !no_lib.contains(&path) && !libs.iter().any(|l| l == path) {
                libs.push(path.to_string());
            }
            memo.insert(path.to_string(), libs.clone());
            libs
        }

        // Fixed pseudo-random DAGs: package `i` imports up to `most` of those
        // below it, in a scrambled order, and every third one repeats its
        // first import at the end.
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for most in [6, 40] {
            let graph: Vec<(String, Vec<String>)> = (0..60u64)
                .map(|i| {
                    let mut imports: Vec<String> = (0..if i == 0 { 0 } else { next(most + 1) })
                        .map(|_| format!("p{}", next(i)))
                        .collect();
                    if i % 3 == 0 {
                        imports.extend(imports.first().cloned());
                    }
                    (format!("p{i}"), imports)
                })
                .collect();
            let borrowed: Vec<(&str, Vec<&str>)> = graph
                .iter()
                .map(|(p, i)| (p.as_str(), i.iter().map(String::as_str).collect()))
                .collect();
            let borrowed: Vec<(&str, &[&str])> =
                borrowed.iter().map(|(p, i)| (*p, i.as_slice())).collect();
            let no_lib = ["p3", "p17", "p40"];

            let mut memo = HashMap::new();
            let roots: [&[&str]; 8] = [
                &["p59"],
                &["p58"],
                &["p31"],
                &["p17"],
                &["p31", "p59", "p58"],
                &["p59", "p58", "p31"],
                &["p5", "p17", "p44", "p17", "p5"],
                &["p40", "p3", "p0"],
            ];
            for roots in roots {
                let want = merged(
                    roots
                        .iter()
                        .map(|root| composed(&graph, &no_lib, root, &mut memo)),
                );
                assert_eq!(
                    libs_in(&borrowed, &no_lib, roots).expect("libs"),
                    want,
                    "at most {most} imports, from {roots:?}"
                );
            }
        }
    }

    /// Go refuses packages that import each other. The walk names them in its
    /// error, and does not hang.
    #[test]
    fn libs_report_an_import_cycle() {
        let err = |graph, roots| format!("{:#}", libs_in(graph, &[], roots).expect_err("cycle"));
        assert_eq!(
            err(
                &[
                    ("main", &["fine", "x"]),
                    ("fine", &[]),
                    ("x", &["fine", "y"]),
                    ("y", &["x"]),
                ],
                &["main"]
            ),
            "import cycle not allowed: x -> y -> x"
        );
        assert_eq!(
            err(&[("x", &["x"])], &["x"]),
            "import cycle not allowed: x -> x"
        );
    }

    /// A package nobody listed is an error, not a silently shorter list.
    #[test]
    fn libs_refuse_a_package_that_was_not_listed() {
        let mut table = PackageTable::default();
        let top = table.id("top");
        let imports = vec![table.id("missing")];
        table.packages[top]
            .listing
            .set(Listing { lib: None, imports })
            .expect("listed once");
        let err = table.libs(&[top]).expect_err("not listed");
        assert_eq!(format!("{err:#}"), "missing was not listed");
    }

    fn make_get_req(addr: Addr, workspace_root: &std::path::Path) -> GetRequest {
        GetRequest {
            request_id: "test".to_string(),
            addr,
            states: vec![host_variant_state()],
            executor: test_executor(workspace_root),
        }
    }

    async fn provider_get(p: &Provider, addr: Addr) -> Result<GetResponse, GetError> {
        let ctoken = StdCancellationToken::new();
        let workspace = p.inner.workspace_root.clone();
        p.get(make_get_req(addr, &workspace), &ctoken).await
    }

    #[test]
    fn test_load_go_mod_merges_go_sum_for_indirect_modules() {
        require_go!();
        // A go.mod that is not tidy: it requires oauth2 but not x/net, and only
        // go.sum has x/net's version. load_go_mod must return x/net too. Without
        // it, the import of x/net/context/ctxhttp in oauth2/internal is silently
        // dropped.
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("go.mod"),
            "module infiot.com/infiot/tools/gogithub\n\ngo 1.12\n\nrequire golang.org/x/oauth2 v0.0.0-20200107190931-bf48bf16ab8d\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("go.sum"),
            "golang.org/x/net v0.0.0-20190108225652-1e06a53dbb7e h1:bRhVy7zSSasaqNksaRZiA5EEI+Ei4I1nO5Jh72wfHlg=\n\
golang.org/x/net v0.0.0-20190108225652-1e06a53dbb7e/go.mod h1:mL1N/T3taQHkDXs73rZJwtUhF3w3ftmwwsq0BUmARs4=\n\
golang.org/x/oauth2 v0.0.0-20200107190931-bf48bf16ab8d h1:pE8b58s1HRDMi8RDc79m0HISf9D4TzseP40cEA6IGfs=\n",
        )
        .unwrap();

        let p = Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let data = p.inner.load_go_mod(dir.path()).expect("load_go_mod");

        let net = find_module_for_import("golang.org/x/net/context/ctxhttp", &data.requires)
            .expect("x/net must resolve via go.sum even though go.mod omits it");
        assert_eq!(net.0, "golang.org/x/net");
        assert_eq!(net.1, "v0.0.0-20190108225652-1e06a53dbb7e");

        // A module that go.mod lists is there once: go.sum adds no second entry.
        let oauth2 = find_module_for_import("golang.org/x/oauth2", &data.requires).unwrap();
        assert_eq!(oauth2.1, "v0.0.0-20200107190931-bf48bf16ab8d");
        let oauth2_count = data
            .requires
            .iter()
            .filter(|(m, _)| m == "golang.org/x/oauth2")
            .count();
        assert_eq!(
            oauth2_count, 1,
            "go.mod module must not be duplicated by go.sum"
        );
    }

    // ---- simple_lib ----

    #[tokio::test]
    async fn test_simple_lib_build_lib_driver() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("", "build_lib")).await.unwrap();
        assert_eq!(resp.target_spec.driver, "go.compile");
    }

    #[tokio::test]
    async fn test_simple_lib_build_lib_out_has_a_group() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("", "build_lib")).await.unwrap();
        let out = resp.target_spec.config.get("out").unwrap();
        assert!(matches!(out, Value::Map(m) if m.contains_key("a")));
    }

    #[tokio::test]
    async fn test_simple_lib_no_build_target() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let result = provider_get(&p, make_addr("", "build")).await;
        assert!(matches!(result, Err(GetError::NotFound)));
    }

    #[tokio::test]
    async fn test_simple_lib_golist_target() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        // _golist should return a spec without calling executor
        let ctoken = StdCancellationToken::new();
        let req = GetRequest {
            request_id: "test".to_string(),
            addr: make_addr("", "_golist"),
            states: vec![host_variant_state()],
            executor: Arc::new(GoListTestExecutor {
                workspace_root: sandbox.path().to_path_buf(),
                source_map: HashMap::new(),
                states: vec![host_variant_state()],
            }),
        };
        let resp = p.get(req, &ctoken).await.unwrap();
        assert_eq!(resp.target_spec.driver, "go.golist");
        let out = match resp.target_spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        assert!(out.contains_key("pkg"));
    }

    // Every caller must go through the executor, also one that finds the package
    // in the cache, because the executor registers the dep edge of the caller.
    // Without that edge, a cycle between targets is a deadlock in the memoizer
    // and not a `CycleError`. The counter also counts `note_dep`, which calls
    // `result` by default.
    #[tokio::test]
    async fn read_golist_package_calls_executor_for_every_caller() {
        require_go!();

        struct CountingExecutor {
            inner: Arc<dyn ProviderExecutor>,
            result_calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl ProviderExecutor for CountingExecutor {
            fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
                self.result_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.inner.result(addr)
            }
            fn query<'a>(
                &'a self,
                m: &'a hmodel::htmatcher::Matcher,
                extra_skip: &'a [String],
            ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
                self.inner.query(m, extra_skip)
            }
        }

        let sandbox = copy_fixture("simple_lib");
        let inner: Arc<dyn ProviderExecutor> = Arc::new(GoListTestExecutor {
            workspace_root: sandbox.path().to_path_buf(),
            source_map: HashMap::new(),
            states: vec![host_variant_state()],
        });
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let executor: Arc<dyn ProviderExecutor> = Arc::new(CountingExecutor {
            inner,
            result_calls: Arc::clone(&counter),
        });

        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let golist = make_addr("", "_golist");

        p.inner
            .read_golist_package(Arc::clone(&executor), &golist)
            .await
            .unwrap();
        p.inner
            .read_golist_package(Arc::clone(&executor), &golist)
            .await
            .unwrap();

        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "every read_golist_package must call executor.result so all \
             callers register the parent → golist edge in DepDag"
        );
    }

    /// The plugin interface builds a plugin where there is no runtime, and
    /// calls it in one.
    #[test]
    fn a_provider_built_outside_a_runtime_takes_the_calls() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let root = sandbox.path().to_path_buf();
        let p = Provider::with_config(root.clone(), Config::default(), None).expect("a provider");
        let executor: Arc<dyn ProviderExecutor> = Arc::new(GoListTestExecutor {
            workspace_root: root,
            source_map: HashMap::new(),
            states: vec![host_variant_state()],
        });
        let golist = make_addr("", "_golist");
        let listed = test_runtime().block_on(p.inner.read_golist_package(executor, &golist));
        listed.expect("the package");
    }

    // A target name that the go provider does not own (e.g. a buildfile codegen
    // target in a Go package's directory) must be `NotFound` WITHOUT resolving
    // `_golist`. The `label(go_src)` query in `_golist` calls `get_spec` for this
    // same addr, which would report a false `CycleError`. `Engine::query` would
    // then silently drop the target: `q codegen .` would miss targets that `q
    // all .` finds, because the latter matches on the addr and needs no spec.
    #[tokio::test]
    async fn foreign_target_name_not_found_without_golist_resolve() {
        require_go!();

        // The guard for foreign names is on by default in `Provider::new`.
        struct BailExecutor {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl ProviderExecutor for BailExecutor {
            fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let a = addr.format();
                Box::pin(async move { anyhow::bail!("BailExecutor: result called for {a}") })
            }
            fn query<'a>(
                &'a self,
                _m: &'a hmodel::htmatcher::Matcher,
                _extra_skip: &'a [String],
            ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async { anyhow::bail!("BailExecutor: query called") })
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("go.mod"), "module example.com/x\n").unwrap();
        let p = Provider::new(dir.path().to_path_buf(), test_runtime()).unwrap();

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let executor: Arc<dyn ProviderExecutor> = Arc::new(BailExecutor {
            calls: Arc::clone(&calls),
        });
        let ctoken = StdCancellationToken::new();
        let req = GetRequest {
            request_id: "test".to_string(),
            addr: make_addr("", "codegen_gen"),
            states: vec![host_variant_state()],
            executor,
        };

        let res = p.get(req, &ctoken).await;
        assert!(
            matches!(res, Err(GetError::NotFound)),
            "foreign name must be NotFound, got driver: {:?}",
            res.map(|r| r.target_spec.driver)
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "go provider must not resolve _golist (or its go_src query) for a \
             target name it doesn't own — that re-entry is what trips the false cycle"
        );
    }

    // ---- with_dep ----

    #[tokio::test]
    async fn test_with_dep_lib_build_lib_driver() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("lib", "build_lib"))
            .await
            .unwrap();
        assert_eq!(resp.target_spec.driver, "go.compile");
    }

    /// Records every addr handed to `ProviderExecutor::result`.
    struct RecordingExecutor {
        inner: Arc<dyn ProviderExecutor>,
        seen: Arc<parking_lot::Mutex<Vec<String>>>,
    }

    impl ProviderExecutor for RecordingExecutor {
        fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
            self.seen.lock().push(addr.format());
            self.inner.result(addr)
        }
        fn states_under<'a>(
            &'a self,
            prefix: &'a hmodel::htpkg::PkgBuf,
        ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
            self.inner.states_under(prefix)
        }
        fn states_at<'a>(
            &'a self,
            pkg: &'a hmodel::htpkg::PkgBuf,
        ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
            self.inner.states_at(pkg)
        }
        fn query<'a>(
            &'a self,
            m: &'a hmodel::htmatcher::Matcher,
            extra_skip: &'a [String],
        ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
            self.inner.query(m, extra_skip)
        }
    }

    fn recording_get(
        p: &Provider,
        addr: Addr,
    ) -> (
        impl std::future::Future<Output = Result<GetResponse, GetError>> + use<'_>,
        Arc<parking_lot::Mutex<Vec<String>>>,
    ) {
        let workspace = p.inner.workspace_root.clone();
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let executor: Arc<dyn ProviderExecutor> = Arc::new(RecordingExecutor {
            inner: test_executor(&workspace),
            seen: Arc::clone(&seen),
        });
        let req = GetRequest {
            request_id: "test".to_string(),
            addr,
            states: vec![host_variant_state()],
            executor,
        };
        (
            async move {
                let ctoken = StdCancellationToken::new();
                p.get(req, &ctoken).await
            },
            seen,
        )
    }

    fn std_golist_reads(seen: &Arc<parking_lot::Mutex<Vec<String>>>) -> Vec<String> {
        seen.lock()
            .iter()
            .filter(|a| a.starts_with("//@heph/go/std/") && a.contains(":_golist"))
            .cloned()
            .collect()
    }

    /// `encode_stdlib` makes a stdlib import's `build_lib` addr from the path
    /// alone, and `build_lib` does not use the sub-imports. If it read `_golist`,
    /// every `build_lib` would cost an `executor.result()` per std package it
    /// imports, and a sandboxed `go list` when nothing is cached.
    #[tokio::test]
    async fn build_lib_does_not_resolve_stdlib_golist_for_direct_deps() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();

        // `lib` imports `fmt` and nothing else.
        let (fut, seen) = recording_get(&p, make_addr("lib", "build_lib"));
        let resp = fut.await.unwrap();
        assert_eq!(resp.target_spec.driver, "go.compile");

        assert!(
            std_golist_reads(&seen).is_empty(),
            "build_lib must not resolve a stdlib _golist: {:?}",
            std_golist_reads(&seen)
        );

        // The dep must be there: resolving nothing would pass the check above.
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        assert!(
            deps.keys().any(|k| k.contains("fmt")),
            "lib build_lib must still link against fmt: {:?}",
            deps.keys().collect::<Vec<_>>()
        );
    }

    /// The transitive walk needs the sub-imports to go on, so `build` must read
    /// them. Without that read, packages are silently missing from the link.
    #[tokio::test]
    async fn build_still_resolves_stdlib_golist_for_the_transitive_closure() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();

        let (fut, seen) = recording_get(&p, make_addr("cmd", "build"));
        fut.await.unwrap();

        assert!(
            !std_golist_reads(&seen).is_empty(),
            "build's transitive closure must still walk stdlib _golist"
        );
    }

    /// A package of the module at `root`, importing others of it.
    fn write_package(root: &Path, pkg: &str, imports: &[impl AsRef<str>]) {
        let imports: String = imports
            .iter()
            .map(|i| format!("import _ \"example.com/m/{}\"\n", i.as_ref()))
            .collect();
        std::fs::create_dir_all(root.join(pkg)).expect("mkdir");
        std::fs::write(
            root.join(pkg).join("x.go"),
            format!("package {pkg}\n\n{imports}"),
        )
        .expect("write");
    }

    /// A module of `layers` × `width` packages, each importing every package
    /// of the layer below: `width ^ layers` import paths through it. `top`
    /// imports the last layer.
    fn wide_diamond(layers: usize, width: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let write =
            |pkg: &str, imports: Vec<String>| write_package(dir.path(), pkg, imports.as_slice());
        std::fs::write(
            dir.path().join("go.mod"),
            "module example.com/m\n\ngo 1.22\n",
        )
        .expect("write");
        let layer = |l: usize| (0..width).map(move |w| format!("l{l}w{w}")).collect();
        for l in 0..layers {
            for w in 0..width {
                write(
                    &format!("l{l}w{w}"),
                    if l == 0 { vec![] } else { layer(l - 1) },
                );
            }
        }
        write("top", layer(layers - 1));
        dir
    }

    /// What `pkg` of a [`wide_diamond`] links, as one `get` works it out.
    async fn libs_of(
        p: &Provider,
        executor: Arc<dyn ProviderExecutor>,
        pkg: &str,
    ) -> anyhow::Result<Vec<(String, Addr)>> {
        let libs = p
            .inner
            .collect_transitive_libs(
                executor,
                &[format!("example.com/m/{pkg}")],
                &[],
                &VariantRef::new("host", ""),
                &p.inner.workspace_root,
            )
            .await?;
        Ok(libs.libs.clone())
    }

    async fn libs_of_top(p: &Provider, executor: Arc<dyn ProviderExecutor>) -> Vec<(String, Addr)> {
        libs_of(p, executor, "top").await.expect("collect")
    }

    /// A walk uses the listings of the walks that ended before it. It lists only
    /// the packages they did not, and links what it would link on its own.
    #[tokio::test]
    async fn a_finished_closure_is_reused_by_another_root() {
        require_go!();
        let dir = wide_diamond(4, 3);
        write_package(dir.path(), "other", &["l2w1", "fresh"]);
        write_package(dir.path(), "fresh", &["l0w2"]);
        let provider =
            || Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let clean = libs_of(&provider(), test_executor(dir.path()), "other")
            .await
            .expect("clean");
        // `l2w1` and the six packages below it, `fresh`, `other`.
        assert_eq!(clean.len(), 9, "{clean:?}");

        let p = provider();
        libs_of_top(&p, test_executor(dir.path())).await;
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let executor = Arc::new(RecordingExecutor {
            inner: test_executor(dir.path()),
            seen: Arc::clone(&seen),
        });
        assert_eq!(libs_of(&p, executor, "other").await.expect("reuse"), clean);

        let mut asked = seen.lock().clone();
        asked.sort();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[0].starts_with("//fresh:_golist"), "{asked:?}");
        assert!(asked[1].starts_with("//other:_golist"), "{asked:?}");
    }

    /// A failed listing is not kept, and neither is a result that misses it: the
    /// same provider then gives what a new one gives. The listing of `top`
    /// succeeded, so `top` is not listed again.
    #[tokio::test]
    async fn a_listing_that_failed_once_leaves_nothing_behind() {
        require_go!();
        let dir = wide_diamond(4, 3);
        let provider =
            || Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let clean = libs_of_top(&provider(), test_executor(dir.path())).await;

        let p = provider();
        let failing = HeldExecutor::new(dir.path(), |pkg| (pkg == "l0w1").then(fails));
        let err = libs_of(&p, failing, "top")
            .await
            .expect_err("the listing failed");
        assert!(format!("{err:#}").contains("listing failed"), "{err:#}");

        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recording = Arc::new(RecordingExecutor {
            inner: test_executor(dir.path()),
            seen: Arc::clone(&seen),
        });
        assert_eq!(libs_of_top(&p, recording).await, clean);
        let asked = seen.lock().clone();
        assert!(
            asked.iter().any(|a| a.starts_with("//l0w1:_golist"))
                && !asked.iter().any(|a| a.starts_with("//top:")),
            "{asked:?}"
        );
    }

    /// A package that many others import is listed once per walk, not once per
    /// import path to it.
    #[tokio::test]
    async fn a_wide_diamond_is_listed_once_per_package() {
        require_go!();
        let dir = wide_diamond(5, 3);
        let p = Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let executor = Arc::new(RecordingExecutor {
            inner: test_executor(dir.path()),
            seen: Arc::clone(&seen),
        });
        let libs = libs_of_top(&p, executor).await;

        // Deps first, each layer in import order.
        let mut want: Vec<String> = (0..5)
            .flat_map(|l| (0..3).map(move |w| format!("example.com/m/l{l}w{w}")))
            .collect();
        want.push("example.com/m/top".to_string());
        assert_eq!(
            libs.iter().map(|(ip, _)| ip.clone()).collect::<Vec<_>>(),
            want
        );

        let mut asked = seen.lock().clone();
        asked.sort();
        let total = asked.len();
        asked.dedup();
        assert_eq!(
            (total, asked.len()),
            (16, 16),
            "one listing per package: {asked:?}"
        );
    }

    /// What a listing waits for before it is read, or fails with.
    type Hold = BoxFuture<'static, anyhow::Result<()>>;
    type HoldOf = dyn Fn(&str) -> Option<Hold> + Send + Sync;

    /// Holds each listing for whose package `hold` returns something.
    struct HeldExecutor {
        inner: Arc<dyn ProviderExecutor>,
        hold: Box<HoldOf>,
        /// How many held listings were asked for.
        calls: AtomicUsize,
        /// A permit for each of them.
        asked: tokio::sync::Semaphore,
    }

    impl HeldExecutor {
        fn new(
            root: &Path,
            hold: impl Fn(&str) -> Option<Hold> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Self::over(test_executor(root), hold)
        }

        fn over(
            inner: Arc<dyn ProviderExecutor>,
            hold: impl Fn(&str) -> Option<Hold> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                inner,
                hold: Box::new(hold),
                calls: AtomicUsize::new(0),
                asked: tokio::sync::Semaphore::new(0),
            })
        }

        /// Waits until `n` more held listings were asked for.
        async fn asked(&self, n: u32) {
            soon("the listings are asked for", self.asked.acquire_many(n))
                .await
                .expect("open")
                .forget();
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    /// Waits for `f`. Only a hang makes it reach the timeout.
    async fn soon<F: std::future::Future>(what: &str, f: F) -> F::Output {
        tokio::time::timeout(std::time::Duration::from_secs(30), f)
            .await
            .unwrap_or_else(|_| panic!("hung: {what}"))
    }

    fn after(gate: &Arc<tokio::sync::Semaphore>) -> Hold {
        let gate = Arc::clone(gate);
        Box::pin(async move {
            gate.acquire().await.context("closed")?.forget();
            Ok(())
        })
    }

    fn fails() -> Hold {
        Box::pin(async { anyhow::bail!("listing failed") })
    }

    fn together(barrier: &Arc<tokio::sync::Barrier>) -> Hold {
        let barrier = Arc::clone(barrier);
        Box::pin(async move {
            barrier.wait().await;
            Ok(())
        })
    }

    impl ProviderExecutor for HeldExecutor {
        fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
            Box::pin(async move {
                if let Some(hold) = (self.hold)(addr.package.as_str()) {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    self.asked.add_permits(1);
                    hold.await?;
                }
                self.inner.result(addr).await
            })
        }
        fn states_under<'a>(
            &'a self,
            prefix: &'a hmodel::htpkg::PkgBuf,
        ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
            self.inner.states_under(prefix)
        }
        fn query<'a>(
            &'a self,
            m: &'a hmodel::htmatcher::Matcher,
            extra_skip: &'a [String],
        ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
            self.inner.query(m, extra_skip)
        }
    }

    /// Two `get`s that need the same imports at once each ask the engine for
    /// them. A `get` that waited for the other instead would hide its dependency
    /// from the engine, and a cycle through it would hang. Both get what one
    /// alone gets, in the same order.
    #[tokio::test]
    async fn concurrent_walks_each_ask_the_engine_and_agree() {
        require_go!();
        let dir = wide_diamond(4, 3);
        let alone = libs_of_top(
            &Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider"),
            test_executor(dir.path()),
        )
        .await;

        let p = Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let both = Arc::new(tokio::sync::Barrier::new(2));
        let executor = || {
            let both = Arc::clone(&both);
            HeldExecutor::new(dir.path(), move |pkg| {
                (pkg == "top").then(|| together(&both))
            })
        };
        let (a, b) = soon(
            "one walk waits for the other",
            futures::future::join(libs_of_top(&p, executor()), libs_of_top(&p, executor())),
        )
        .await;
        assert_eq!(a, alone);
        assert_eq!(b, alone);
    }

    /// The same for the direct libs of a compile. The two `get`s need the same
    /// answer, and neither waits for the other to work it out.
    #[tokio::test]
    async fn concurrent_direct_libs_each_ask_the_engine_and_agree() {
        require_go!();
        let dir = wide_diamond(1, 2);
        let p = Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let both = Arc::new(tokio::sync::Barrier::new(2));
        let direct = || {
            let both = Arc::clone(&both);
            let executor = HeldExecutor::new(dir.path(), move |pkg| {
                (pkg == "l0w1").then(|| together(&both))
            });
            let imports = ["l0w1", "l0w0"].map(|i| format!("example.com/m/{i}"));
            let p = &p.inner;
            async move {
                let vref = VariantRef::new("host", "");
                p.collect_direct_libs(executor, &imports, &[], &vref, &p.workspace_root)
                    .await
                    .expect("direct libs")
            }
        };
        let (a, b) = soon(
            "one get waits for the other",
            futures::future::join(direct(), direct()),
        )
        .await;
        let want: Vec<(String, Addr)> = ["l0w0", "l0w1"]
            .iter()
            .map(|pkg| (format!("example.com/m/{pkg}"), make_addr(pkg, "build_lib")))
            .collect();
        assert_eq!(a.libs, want);
        assert_eq!(b.libs, want);
    }

    /// Every walk that meets packages that import each other reports an error,
    /// whether the walks run at the same time or one after another. No walk waits
    /// inside the cycle, and none leaves an answer that another would use.
    #[tokio::test]
    async fn every_walk_reports_a_go_import_cycle() {
        require_go!();
        const WALKS: usize = 3;
        let dir = wide_diamond(1, 1);
        for (pkg, import) in [("main1", "x"), ("main2", "y"), ("x", "y"), ("y", "x")] {
            write_package(dir.path(), pkg, &[import]);
        }
        let p = Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let refused = |libs: anyhow::Result<Vec<(String, Addr)>>| {
            let err = format!("{:#}", libs.expect_err("a cycle has no libs"));
            assert!(err.contains("import cycle not allowed"), "{err}");
        };

        // All are at `x` or `y` before any gets past it.
        let all = Arc::new(tokio::sync::Barrier::new(WALKS));
        let walk = |pkg| {
            let (all, first) = (Arc::clone(&all), AtomicUsize::new(0));
            let executor = HeldExecutor::new(dir.path(), move |pkg| {
                (["x", "y"].contains(&pkg) && first.fetch_add(1, Ordering::SeqCst) == 0)
                    .then(|| together(&all))
            });
            libs_of(&p, executor, pkg)
        };
        let ends = soon(
            "a walk waits in the cycle",
            futures::future::join_all(["main1", "main2", "x"].map(walk)),
        )
        .await;
        assert_eq!(ends.len(), WALKS);
        ends.into_iter().for_each(refused);

        for pkg in ["main1", "y"] {
            let later = libs_of(&p, test_executor(dir.path()), pkg);
            refused(soon("a later walk hangs", later).await);
        }
    }

    /// Answers from what `inner` answered before, and lets others run first.
    struct ReplayExecutor {
        inner: Arc<dyn ProviderExecutor>,
        results: parking_lot::Mutex<HashMap<Addr, Arc<EResult>>>,
    }

    impl ProviderExecutor for ReplayExecutor {
        fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
            Box::pin(async move {
                let known = self.results.lock().get(addr).cloned();
                if let Some(result) = known {
                    tokio::task::yield_now().await;
                    return Ok(result);
                }
                let result = self.inner.result(addr).await?;
                self.results
                    .lock()
                    .insert(addr.clone(), Arc::clone(&result));
                Ok(result)
            })
        }
        fn states_under<'a>(
            &'a self,
            prefix: &'a hmodel::htpkg::PkgBuf,
        ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
            self.inner.states_under(prefix)
        }
        fn query<'a>(
            &'a self,
            m: &'a hmodel::htmatcher::Matcher,
            extra_skip: &'a [String],
        ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
            self.inner.query(m, extra_skip)
        }
    }

    /// Many walks in parallel, of which a third fail and a third are dropped at
    /// some listing. Each of the others ends, with what a walk alone gives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn walks_survive_others_that_fail_or_are_dropped() {
        require_go!();
        const ROUNDS: usize = 40;
        const WALKS: usize = 24;
        let dir = wide_diamond(5, 4);
        let roots = ["top", "l4w0", "l4w3", "l3w1", "l2w2"];
        let provider =
            || Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let replay: Arc<dyn ProviderExecutor> = Arc::new(ReplayExecutor {
            inner: test_executor(dir.path()),
            results: Default::default(),
        });
        let mut clean = HashMap::new();
        for root in roots {
            let libs = libs_of(&provider(), Arc::clone(&replay), root).await;
            clean.insert(root, libs.expect("clean"));
        }

        let (mut survived, mut failed, mut dropped) = (0, 0, 0);
        for round in 0..ROUNDS {
            let p = Arc::new(provider());
            let walks: Vec<_> = (0..WALKS)
                .map(|n| {
                    let root = roots[(n + round) % roots.len()];
                    // The number of the listing that ends this walk, if one does.
                    let last = (n + round) % 7;
                    let nth = AtomicUsize::new(0);
                    let executor = HeldExecutor::over(Arc::clone(&replay), move |_| {
                        (n % 3 != 0 && nth.fetch_add(1, Ordering::SeqCst) == last).then(|| {
                            if n % 3 == 1 {
                                fails()
                            } else {
                                Box::pin(std::future::pending())
                            }
                        })
                    });
                    (n, root, walk(&p, &executor, root), executor)
                })
                .collect();
            for (n, root, mut task, executor) in walks {
                // A walk that never reaches the listing that ends it survives.
                let end = tokio::select! {
                    end = soon("a walk left behind", &mut task) => Some(end.expect("no panic")),
                    () = executor.asked(1), if n % 3 == 2 => None,
                };
                match end {
                    None => {
                        task.abort();
                        dropped += 1;
                    }
                    Some(Ok(libs)) => {
                        assert_eq!(libs, clean[root], "round {round}, walk {n} of {root}");
                        survived += 1;
                    }
                    Some(Err(err)) => {
                        assert_eq!(n % 3, 1, "round {round}, walk {n} of {root}: {err:#}");
                        failed += 1;
                    }
                }
            }
        }
        assert!(
            survived >= ROUNDS * WALKS / 3 && failed > 0 && dropped > 0,
            "{survived} survived, {failed} failed, {dropped} were dropped"
        );
    }

    type LibsTask = tokio::task::JoinHandle<anyhow::Result<Vec<(String, Addr)>>>;

    fn walk(p: &Arc<Provider>, executor: &Arc<HeldExecutor>, pkg: &'static str) -> LibsTask {
        let (p, executor) = (Arc::clone(p), Arc::clone(executor));
        tokio::spawn(async move { libs_of(&p, executor, pkg).await })
    }

    /// A walk of `top` of a one-layer [`wide_diamond`], asking for each of its
    /// `width` packages and getting none.
    struct Stuck {
        walk: LibsTask,
        fail: Arc<tokio::sync::Semaphore>,
    }

    impl Stuck {
        async fn new(p: &Arc<Provider>, width: usize) -> Self {
            let fail = Arc::new(tokio::sync::Semaphore::new(0));
            let executor = HeldExecutor::new(&p.inner.workspace_root, {
                let fail = Arc::clone(&fail);
                move |pkg| {
                    pkg.starts_with("l0").then(|| -> Hold {
                        let fail = after(&fail);
                        Box::pin(async move {
                            fail.await?;
                            fails().await
                        })
                    })
                }
            });
            let walk = walk(p, &executor, "top");
            executor.asked(width as u32).await;
            Self { walk, fail }
        }

        async fn ends_dropped(self) {
            self.walk.abort();
            let end = soon("the walk is dropped", self.walk).await;
            assert!(end.is_err_and(|e| e.is_cancelled()));
        }

        async fn ends_failed(self) {
            self.fail.add_permits(1);
            let end = soon("the walk fails", self.walk).await.expect("no panic");
            let err = end.expect_err("a listing failed");
            assert!(format!("{err:#}").contains("listing failed"), "{err:#}");
        }
    }

    /// A walk leaves the packages that another walk is asking for to that walk.
    /// When the other ends before it has read any of them, the first asks for all
    /// of them at once. One at a time would be slow: every walk that survives a
    /// failed one would list its packages in sequence.
    async fn takes_over<F: std::future::Future<Output = ()>>(end: impl FnOnce(Stuck) -> F) {
        const WIDTH: usize = 5;
        let dir = wide_diamond(1, WIDTH);
        let provider =
            || Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let clean = libs_of_top(&provider(), test_executor(dir.path())).await;
        assert_eq!(clean.len(), WIDTH + 1);

        let p = Arc::new(provider());
        let a = Stuck::new(&p, WIDTH).await;

        // The first listing waits for `first`, the others for each other.
        let first = Arc::new(tokio::sync::Semaphore::new(0));
        let b = HeldExecutor::new(dir.path(), {
            let first = Arc::clone(&first);
            let rest = Arc::new(tokio::sync::Barrier::new(WIDTH - 1));
            let nth = AtomicUsize::new(0);
            move |pkg| {
                pkg.starts_with("l0")
                    .then(|| match nth.fetch_add(1, Ordering::SeqCst) {
                        0 => after(&first),
                        _ => together(&rest),
                    })
            }
        });
        let walk_b = walk(&p, &b, "top");
        b.asked(1).await;
        assert_eq!(b.calls(), 1, "the rest is left to A");

        end(a).await;
        first.add_permits(1);
        let libs = soon("B asks for the rest together", walk_b)
            .await
            .expect("no panic")
            .expect("B's libs");
        assert_eq!(libs, clean);
        assert_eq!(b.calls(), WIDTH);
    }

    #[tokio::test]
    async fn a_walk_takes_over_from_one_that_was_dropped() {
        require_go!();
        takes_over(Stuck::ends_dropped).await;
    }

    #[tokio::test]
    async fn a_walk_takes_over_from_one_that_failed() {
        require_go!();
        takes_over(Stuck::ends_failed).await;
    }

    /// A walk does not first wait for every listing of its own: one slow listing
    /// would delay the packages that it can list meanwhile.
    #[tokio::test]
    async fn a_busy_walk_takes_over_from_one_that_was_dropped() {
        require_go!();
        const WIDTH: usize = 3;
        let dir = wide_diamond(1, WIDTH);
        write_package(dir.path(), "busy", &["quick", "slow", "top"]);
        write_package(dir.path(), "quick", &[""; 0]);
        write_package(dir.path(), "slow", &[""; 0]);
        let provider =
            || Provider::new(dir.path().to_path_buf(), test_runtime()).expect("provider");
        let clean = libs_of(&provider(), test_executor(dir.path()), "busy")
            .await
            .expect("clean");

        let p = Arc::new(provider());
        let a = Stuck::new(&p, WIDTH).await;
        let quick = Arc::new(tokio::sync::Semaphore::new(0));
        let slow = Arc::new(tokio::sync::Semaphore::new(0));
        let b = HeldExecutor::new(dir.path(), {
            let (quick, slow) = (Arc::clone(&quick), Arc::clone(&slow));
            move |pkg| match pkg {
                "quick" => Some(after(&quick)),
                "slow" => Some(after(&slow)),
                pkg if pkg.starts_with("l0") => Some(Box::pin(async { Ok(()) })),
                _ => None,
            }
        });
        let walk_b = walk(&p, &b, "busy");
        b.asked(2).await;
        assert_eq!(b.calls(), 2, "the rest is left to A");

        a.ends_dropped().await;
        quick.add_permits(1);
        // `slow` is still being listed.
        b.asked(WIDTH as u32).await;
        slow.add_permits(1);
        let libs = soon("B ends", walk_b)
            .await
            .expect("no panic")
            .expect("B's libs");
        assert_eq!(libs, clean);
        assert_eq!(b.calls(), 2 + WIDTH);
    }

    #[tokio::test]
    async fn test_with_dep_cmd_build_lib_has_dep_on_lib() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("cmd", "build_lib"))
            .await
            .unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        let has_lib_dep = deps.keys().any(|k| k.contains("lib"));
        assert!(
            has_lib_dep,
            "cmd build_lib should depend on lib: got {:?}",
            deps.keys().collect::<Vec<_>>()
        );
    }

    /// The `facts_<ip>` dep of a spec, without its `|facts` selector.
    fn facts_dep(spec: &hplugin::provider::TargetSpec, import_path: &str) -> Option<String> {
        let Some(Value::Map(deps)) = spec.config.get("deps") else {
            panic!("expected deps map");
        };
        let group = crate::plugingo::driver_lint::import_path_to_facts_group(import_path);
        match deps.get(&group)? {
            Value::List(items) => match items.as_slice() {
                [Value::String(s)] => Some(
                    s.strip_suffix("|facts")
                        .unwrap_or_else(|| panic!("{group} must select |facts: {s}"))
                        .to_string(),
                ),
                other => panic!("{group}: one dep expected, got {other:?}"),
            },
            other => panic!("{group} must be a list, got {other:?}"),
        }
    }

    /// The `std_facts` dep of a spec (`<addr>|facts`) and its
    /// `std_facts_imports`, or `None` when it reads no std facts.
    fn std_facts_dep(spec: &hplugin::provider::TargetSpec) -> Option<(String, Vec<String>)> {
        use crate::plugingo::driver_lint_std_facts::STD_FACTS_GROUP;
        let Some(Value::Map(deps)) = spec.config.get("deps") else {
            panic!("expected deps map");
        };
        let addr = match deps.get(STD_FACTS_GROUP)? {
            Value::List(items) => match items.as_slice() {
                [Value::String(s)] => s.clone(),
                other => panic!("{STD_FACTS_GROUP}: one dep expected, got {other:?}"),
            },
            other => panic!("{STD_FACTS_GROUP} must be a list, got {other:?}"),
        };
        let imports = match spec.config.get("std_facts_imports") {
            Some(Value::List(l)) => l
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => panic!("std_facts_imports entry {other:?}"),
                })
                .collect(),
            other => panic!("std_facts_imports must be a list beside the dep, got {other:?}"),
        };
        Some((addr, imports))
    }

    /// An analyzed package, and an unlinted package's `_lint-facts`, read the
    /// facts of every std import from ONE dep: the `facts` output of
    /// `@heph/go/std:_lint-facts`, at the archive's args. They also hash the list
    /// of their std imports. No std package has a `_lint-facts` of its own. The
    /// std target is a `go.lint_std_facts` with no labels, and its only dep is
    /// the govet tool.
    #[tokio::test]
    async fn test_lint_facts_wiring_for_std_imports() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let std_addr = crate::plugingo::driver_lint_std_facts::std_facts_addr(
            VariantRef::new("host", "").to_args(),
        );
        let want_dep = format!("{}|facts", std_addr.format());

        // An unlinted first-party package's `_lint-facts` (lib imports fmt).
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let lib_facts = provider_get(&p, make_addr("lib", "_lint-facts"))
            .await
            .unwrap()
            .target_spec;
        assert_eq!(
            std_facts_dep(&lib_facts),
            Some((want_dep.clone(), vec!["fmt".to_string()]))
        );
        assert!(
            facts_dep(&lib_facts, "fmt").is_none(),
            "no per-import std dep"
        );

        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let analyze = provider_get(&p, make_addr("cmd", "_lint-analyze"))
            .await
            .unwrap()
            .target_spec;
        let (dep, imports) = std_facts_dep(&analyze).expect("cmd reads std facts");
        assert_eq!(dep, want_dep);
        assert_eq!(imports, vec!["fmt".to_string()]);
        assert!(
            facts_dep(&analyze, "fmt").is_none(),
            "no per-import std dep"
        );
        // The analyze unit still compiles against fmt's archive.
        let Some(Value::Map(deps)) = analyze.config.get("deps") else {
            panic!("deps map");
        };
        assert!(
            deps.contains_key(&crate::plugingo::addr_util::import_path_to_dep_group("fmt")),
            "{deps:?}"
        );

        // A std package has no `_lint-facts` of its own.
        assert!(matches!(
            provider_get(&p, make_addr("@heph/go/std/fmt", "_lint-facts")).await,
            Err(GetError::NotFound)
        ));

        let spec = provider_get(&p, std_addr).await.unwrap().target_spec;
        assert_eq!(spec.driver, "go.lint_std_facts");
        assert!(spec.labels.is_empty(), "reached only as a dep");
        assert!(matches!(spec.config.get("go_version"), Some(Value::String(v)) if !v.is_empty()));
        assert!(!spec.config.contains_key("race"));
        let Some(Value::Map(deps)) = spec.config.get("deps") else {
            panic!("deps map");
        };
        assert_eq!(
            deps.keys().collect::<Vec<_>>(),
            vec!["govet_tool"],
            "no config, no sources, no per-package deps"
        );
    }

    /// The std `_lint-facts` does not depend on the config: its spec is the same
    /// under two different `.golangci.yml`s.
    #[tokio::test]
    async fn test_lint_facts_spec_ignores_the_config() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let get = |yml: &'static str| {
            let root = sandbox.path().to_path_buf();
            async move {
                std::fs::write(root.join(".golangci.yml"), yml).unwrap();
                let p = provider_with_govet(root, GOVET_SOURCE_ADDR);
                let analyze = provider_get(&p, make_addr("cmd", "_lint-analyze"))
                    .await
                    .unwrap()
                    .target_spec;
                let (std, _) = std_facts_dep(&analyze).unwrap();
                let std = hmodel::htaddr::parse_addr(std.strip_suffix("|facts").unwrap()).unwrap();
                provider_get(&p, std).await.unwrap().target_spec
            }
        };
        let a = get("linters:\n  default: standard\n").await;
        let b = get("linters:\n  default: all\n").await;
        assert_eq!(a.config, b.config);
        assert_eq!(a.addr, b.addr);
    }

    /// An unlinted first-party package (its module has no config) has a
    /// `_lint-facts`, type-checked at the module's `go` directive. In a linted
    /// module it has none, because its `_lint-analyze` writes the facts.
    #[tokio::test]
    async fn test_lint_facts_first_party_only_without_config() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let spec = provider_get(&p, make_addr("lib", "_lint-facts"))
            .await
            .unwrap()
            .target_spec;
        assert_eq!(spec.driver, "go.lint_facts");
        assert!(
            !spec.config.contains_key("go_version"),
            "no toolchain staged"
        );
        assert!(matches!(spec.config.get("lang_version"), Some(Value::String(v)) if !v.is_empty()));
        let Some(Value::Map(deps)) = spec.config.get("deps") else {
            panic!("deps map");
        };
        assert!(deps.contains_key(""), "sources staged as the default group");

        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        assert!(matches!(
            provider_get(&p, make_addr("lib", "_lint-facts")).await,
            Err(GetError::NotFound)
        ));
    }

    /// In a module with no `go` line, the facts of an unlinted package are
    /// type-checked at cmd/go's default language version, as its compile and its
    /// lint are. `run.go` gets golangci-lint's own default.
    #[tokio::test]
    async fn test_lint_facts_first_party_without_go_line() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let go_mod = std::fs::read_to_string(sandbox.path().join("go.mod")).expect("read go.mod");
        let module = go_mod.lines().next().expect("module line");
        std::fs::write(sandbox.path().join("go.mod"), format!("{module}\n")).expect("write go.mod");
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let spec = provider_get(&p, make_addr("lib", "_lint-facts"))
            .await
            .unwrap()
            .target_spec;
        assert_eq!(config_str(&spec, "lang_version"), "1.16");
        assert_eq!(config_str(&spec, "run_go"), "go1.22");
    }

    /// Which target an import's facts come from, by kind of package.
    #[test]
    fn test_lint_facts_addr_by_kind() {
        let sandbox = copy_fixture("with_dep");
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let args = VariantRef::new("host", "").to_args();
        let lib =
            |pkg: &str, name: &str| Addr::new(PkgBuf::from(pkg), name.to_string(), args.clone());
        let name = |a: Option<Addr>| a.map(|a| a.name.clone());
        let std = lib("@heph/go/std/fmt", "build_lib");
        assert_eq!(
            p.inner.lint_facts_addr(&std),
            Some(Addr::new(
                PkgBuf::from(crate::plugingo::target_std::STD_PKG),
                "_lint-facts".to_string(),
                std.args.clone()
            )),
            "every std package: the one std facts target, at the archive's args"
        );
        let tp = lib(
            "@heph/go/thirdparty/github.com/pkg/errors@v0.9.1",
            "build_lib",
        );
        assert_eq!(
            name(p.inner.lint_facts_addr(&tp)).as_deref(),
            Some("_lint-facts")
        );
        let first = lib("lib", "build_lib");
        assert_eq!(
            name(p.inner.lint_facts_addr(&first)).as_deref(),
            Some("_lint-facts")
        );
        assert_eq!(
            name(p.inner.lint_facts_addr(&lib("lib", "build_test_lib"))),
            None
        );

        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        assert_eq!(
            name(p.inner.lint_facts_addr(&first)).as_deref(),
            Some("_lint-analyze")
        );
        assert_eq!(
            name(p.inner.lint_facts_addr(&lib("lib", "build_test_lib"))).as_deref(),
            Some("_lint-analyze-test")
        );
    }

    #[tokio::test]
    async fn test_with_dep_lint_driver_and_facts_wiring() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        // From-source govet, as heph's own repo configures it.
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);

        let resp = provider_get(&p, make_addr("cmd", "_lint-analyze"))
            .await
            .unwrap();
        assert_eq!(resp.target_spec.driver, "go.lint");

        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        assert!(
            deps.keys().any(|k| k == "govet_tool"),
            "_lint-analyze must stage the heph-govet tool: got {:?}",
            deps.keys().collect::<Vec<_>>()
        );
        // `govet` points at a build target, so the staged tool is the one built
        // from heph's own workspace sources.
        let govet_dep = match deps.get("govet_tool").expect("govet_tool group") {
            Value::List(items) => match items.first().expect("one govet dep") {
                Value::String(s) => s.clone(),
                other => panic!("govet dep must be a string, got {other:?}"),
            },
            other => panic!("govet_tool must be a list, got {other:?}"),
        };
        assert!(
            govet_dep.starts_with("//tools/heph-govet:build"),
            "source govet must build the in-workspace tool: got {govet_dep}"
        );

        // cmd imports the first-party `lib`, so its facts feed cmd's analysis:
        // a `facts_*` group must reference lib's `_lint-analyze` target (not its archive).
        let has_lib_facts = deps.iter().any(|(k, v)| {
            k.starts_with("facts_")
                && matches!(v, Value::List(items) if items.iter().any(|it|
                    matches!(it, Value::String(s) if s.contains(":_lint-analyze"))))
        });
        assert!(
            has_lib_facts,
            "cmd _lint-analyze must consume lib's facts via a facts_* group: got {:?}",
            deps.keys().collect::<Vec<_>>()
        );

        // Both the facts and report artifacts are declared outputs.
        let out = match resp.target_spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected out map"),
        };
        assert!(out.contains_key("facts") && out.contains_key("report"));
    }

    /// With the default `govet`, the analyze and format targets stage the plugin's
    /// own heph-govet. They must not build it from source: a workspace that uses
    /// the plugin has no `tools/heph-govet` package.
    #[tokio::test]
    async fn test_lint_and_format_stage_the_plugins_govet_by_default() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).expect("provider");

        for name in ["_lint-analyze", "format-check", "format"] {
            // Formatting is variant-free; lint is not.
            let addr = if name.starts_with("format") {
                make_bare_addr("cmd", name)
            } else {
                make_addr("cmd", name)
            };
            let resp = provider_get(&p, addr).await.unwrap();
            let deps = match resp.target_spec.config.get("deps").unwrap() {
                Value::Map(m) => m,
                other => panic!("{name}: expected deps map, got {other:?}"),
            };
            let govet_dep = match deps.get("govet_tool").expect("govet_tool group") {
                Value::List(items) => match items.first().expect("one govet dep") {
                    Value::String(s) => s.clone(),
                    other => panic!("{name}: govet dep must be a string, got {other:?}"),
                },
                other => panic!("{name}: govet_tool must be a list, got {other:?}"),
            };
            assert_eq!(govet_dep, govet::default_addr(), "{name}");
        }
    }

    // `lint-check` is the gate: it reads the report of `_lint-analyze` and fails on
    // findings. `_lint-analyze` itself exits 0 with findings, so its facts are
    // produced and cached.
    #[tokio::test]
    async fn test_lint_gate_depends_on_analyze_report() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_bare_addr("cmd", "lint-check"))
            .await
            .unwrap();
        assert_eq!(resp.target_spec.driver, "go.lint_gate");

        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        let report = match deps.get("report").unwrap() {
            Value::List(l) => l,
            _ => panic!("report not a list"),
        };
        match &report[0] {
            Value::String(s) => assert!(
                s.contains(":_lint-analyze") && s.ends_with("|report"),
                "gate must consume the analyze target's report output: {s}"
            ),
            _ => panic!("not a string"),
        }
    }

    // `lint` is the fixer: it reads the suggested fixes in the report of
    // `_lint-analyze`, and rewrites the package's sources in place.
    #[tokio::test]
    async fn test_lint_fix_consumes_report_and_sources() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_bare_addr("cmd", "lint"))
            .await
            .unwrap();
        assert_eq!(resp.target_spec.driver, "go.lint_fix");

        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        // Report dep points at the analyze target's report output.
        match deps.get("report").unwrap() {
            Value::List(l) => match &l[0] {
                Value::String(s) => assert!(
                    s.contains(":_lint-analyze") && s.ends_with("|report"),
                    "fix must consume the analyze target's report output: {s}"
                ),
                _ => panic!("report not a string"),
            },
            _ => panic!("report not a list"),
        }
        // Default group carries the package's own sources (rewritten in place).
        match deps.get("").unwrap() {
            Value::List(l) => assert!(!l.is_empty(), "fix must stage package sources"),
            _ => panic!("sources not a list"),
        }
        // Declares its `.go` outputs (parse marks them codegen=in_place).
        match resp.target_spec.config.get("out").unwrap() {
            Value::Map(m) => assert!(m.contains_key("src"), "fix declares src outputs"),
            _ => panic!("out not a map"),
        }
    }

    /// The `""` (sources) dep group of a resolved format spec, as addr strings.
    fn format_source_deps(spec: &hplugin::provider::TargetSpec) -> Vec<String> {
        let deps = match spec.config.get("deps").expect("deps") {
            Value::Map(m) => m,
            other => panic!("deps not a map: {other:?}"),
        };
        match deps.iter().find(|(k, _)| k.is_empty()).map(|(_, v)| v) {
            Some(Value::List(l)) => l
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => panic!("source dep not a string: {other:?}"),
                })
                .collect(),
            other => panic!("default source group missing: {other:?}"),
        }
    }

    /// A resolved format spec through its driver's own `parse`: the fixer for
    /// `go.format`, the check gate otherwise.
    async fn parse_format_spec(
        spec: hplugin::provider::TargetSpec,
    ) -> hplugin::driver::targetdef::TargetDef {
        use crate::plugingo::driver_format::GoFormatDriver;
        use hdriver_support::driver_managed::ManagedDriver as _;
        use hplugin::driver::ParseRequest;
        let driver = if spec.driver == "go.format" {
            GoFormatDriver::fix()
        } else {
            GoFormatDriver::check()
        };
        let req = ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(spec),
        };
        let ct = StdCancellationToken::new();
        let resp = driver.parse(req, &ct).await;
        resp.expect("format spec parses").target_def
    }

    /// The fixer's outputs as `(group, glob pattern, codegen mode)`.
    fn format_outputs(
        def: &hplugin::driver::targetdef::TargetDef,
    ) -> Vec<(
        String,
        String,
        hplugin::driver::targetdef::path::CodegenMode,
    )> {
        use hplugin::driver::targetdef::path::Content;
        def.outputs
            .iter()
            .flat_map(|o| {
                o.paths.iter().map(|p| match &p.content {
                    Content::Glob(g) => (o.group.clone(), g.clone(), p.codegen_tree.clone()),
                    other => panic!("format output is not a glob: {other:?}"),
                })
            })
            .collect()
    }

    // `format-check` is the gate and has no outputs. `format` rewrites the sources
    // in place: its one `in_place` output is the glob that its `""` group stages.
    #[tokio::test]
    async fn test_format_targets_resolve() {
        use crate::plugingo::driver_format::{format_sources_addr, format_sources_pattern};
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let sources = vec![format_sources_addr("cmd").format()];

        let check = provider_get(&p, make_bare_addr("cmd", "format-check"))
            .await
            .unwrap();
        assert_eq!(check.target_spec.driver, "go.format_check");
        assert_eq!(format_source_deps(&check.target_spec), sources);
        let check_def = parse_format_spec(check.target_spec).await;
        assert!(
            check_def.outputs.is_empty(),
            "check gate declares no outputs: {:?}",
            format_outputs(&check_def)
        );

        let fix = provider_get(&p, make_bare_addr("cmd", "format"))
            .await
            .unwrap();
        assert_eq!(fix.target_spec.driver, "go.format");
        // Stages the heph-govet tool + the package's sources, as one fs glob.
        let deps = match fix.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("deps not a map"),
        };
        assert!(deps.iter().any(|(k, _)| k == "govet_tool"), "tool staged");
        assert_eq!(format_source_deps(&fix.target_spec), sources);

        // The spec does not hold the output: the driver derives it at parse.
        let fix_def = parse_format_spec(fix.target_spec).await;
        assert_eq!(
            format_outputs(&fix_def),
            vec![(
                "src".to_string(),
                format_sources_pattern("cmd"),
                hplugin::driver::targetdef::path::CodegenMode::InPlace {
                    write_on_failure: true,
                },
            )],
            "fix declares one in_place glob output, the pattern of its source glob"
        );
    }

    /// Formatting is syntactic: it must cover every `.go` file in the package. A
    /// list from `_golist` (the `GoFiles` of `go list`) would leave out every
    /// `_test.go` file, and `foo_windows.go` in a workspace with no windows
    /// variant.
    #[tokio::test]
    async fn test_format_covers_constraint_excluded_and_test_files() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        // Neither file is in `go list`'s GoFiles for the host variant. Build
        // constraints exclude the first (no test host is both windows and
        // plan9), and the second is a test file.
        let pkg_dir = sandbox.path().join("cmd");
        std::fs::write(
            pkg_dir.join("only_windows.go"),
            "//go:build windows && plan9\n\npackage main\n",
        )
        .unwrap();
        std::fs::write(pkg_dir.join("main_test.go"), "package main\n").unwrap();
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);

        let fix = provider_get(&p, make_bare_addr("cmd", "format"))
            .await
            .unwrap();
        // The sources are one fs glob over the package directory, so no build
        // constraint and no filter of test files applies to them.
        let pattern = crate::plugingo::driver_format::format_sources_pattern("cmd");
        assert_eq!(
            format_source_deps(&fix.target_spec),
            vec![pluginfs::glob_addr(&pattern, &[]).format()]
        );
        // What is staged is written back: the in_place output is that pattern.
        let def = parse_format_spec(fix.target_spec).await;
        let outputs: Vec<String> = format_outputs(&def)
            .into_iter()
            .map(|(_, glob, _)| glob)
            .collect();
        assert_eq!(outputs, vec![pattern.clone()]);

        // The pattern covers both files that `go list` leaves out.
        use wax::Program as _;
        let glob =
            wax::Glob::new(&pattern).unwrap_or_else(|e| panic!("{pattern:?} must compile: {e}"));
        for expected in ["only_windows.go", "main_test.go", "main.go"] {
            assert!(pkg_dir.join(expected).is_file(), "fixture lost {expected}");
            let rel = format!("cmd/{expected}");
            assert!(
                glob.is_match(rel.as_str()),
                "{expected} must be formatted: {pattern:?} misses {rel}"
            );
        }
    }

    /// A state that declares `host` and a second, cross-compiled variant, for the
    /// tests of the lint aggregation.
    fn two_variant_state() -> State {
        let cross = Value::Map(HashMap::from([
            ("goos".to_string(), Value::String("windows".into())),
            ("goarch".to_string(), Value::String("amd64".into())),
        ]));
        let host = Value::Map(HashMap::from([
            ("goos".to_string(), Value::String(current_goos())),
            ("goarch".to_string(), Value::String(current_goarch())),
        ]));
        State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: HashMap::from([(
                "variants".to_string(),
                Value::Map(HashMap::from([
                    ("host".to_string(), host),
                    ("win".to_string(), cross),
                ])),
            )]),
        }
    }

    /// `provider_get` with custom variant declarations. Both the request and the
    /// executor get them, so the mocked `_golist` runs under each variant's own
    /// factors.
    async fn provider_get_with_states(
        p: &Provider,
        addr: Addr,
        states: Vec<State>,
    ) -> Result<GetResponse, GetError> {
        let ctoken = StdCancellationToken::new();
        let workspace = p.inner.workspace_root.clone();
        p.get(
            GetRequest {
                request_id: "test".to_string(),
                addr,
                states: states.clone(),
                executor: Arc::new(GoListTestExecutor {
                    workspace_root: workspace,
                    source_map: HashMap::new(),
                    states,
                }),
            },
            &ctoken,
        )
        .await
    }

    /// The string entries of a spec's dep group.
    fn dep_group(spec: &hplugin::provider::TargetSpec, group: &str) -> Vec<String> {
        let deps = match spec.config.get("deps").expect("deps") {
            Value::Map(m) => m,
            other => panic!("deps not a map: {other:?}"),
        };
        match deps.get(group) {
            Some(Value::List(l)) => l
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => panic!("dep entry not a string: {other:?}"),
                })
                .collect(),
            other => panic!("dep group `{group}` missing: {other:?}"),
        }
    }

    /// The gate is one bare addr, with one `_lint-analyze` report dep per declared
    /// variant. One variant alone would report only on the files that its build
    /// constraints select.
    #[tokio::test]
    async fn test_lint_check_aggregates_every_variants_report() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);

        let resp = provider_get_with_states(
            &p,
            make_bare_addr("cmd", "lint-check"),
            vec![two_variant_state()],
        )
        .await
        .unwrap();
        assert_eq!(resp.target_spec.driver, "go.lint_gate");

        let reports = dep_group(&resp.target_spec, "report");
        assert_eq!(
            reports.len(),
            2,
            "one analyze report per declared variant: {reports:?}"
        );
        for v in ["v=host", "v=win"] {
            assert!(
                reports.iter().any(|r| r.contains(":_lint-analyze")
                    && r.contains(v)
                    && r.ends_with("|report")),
                "gate must consume {v}'s analyze report: {reports:?}"
            );
        }
    }

    /// The fixer's sources are those of all variants. A file that only one
    /// variant's build constraints select is analyzed under that variant, so it
    /// can get a fix, and the engine writes a fix only to a declared output. With
    /// one fixer per variant, two targets would declare the same file as a
    /// `codegen = in_place` output.
    #[tokio::test]
    async fn test_lint_fix_unions_sources_across_variants() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        // One file per variant, which the other's `go list` leaves out. A name
        // that ends in `_windows.go` is itself a build constraint, so the
        // non-windows file must not be named `not_windows.go`.
        let pkg_dir = sandbox.path().join("cmd");
        std::fs::write(
            pkg_dir.join("only_windows.go"),
            "//go:build windows\n\npackage main\n",
        )
        .unwrap();
        std::fs::write(
            pkg_dir.join("elsewhere.go"),
            "//go:build !windows\n\npackage main\n",
        )
        .unwrap();
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);

        let resp =
            provider_get_with_states(&p, make_bare_addr("cmd", "lint"), vec![two_variant_state()])
                .await
                .unwrap();
        assert_eq!(resp.target_spec.driver, "go.lint_fix");

        let out = match resp.target_spec.config.get("out").expect("out") {
            Value::Map(m) => match m.iter().find(|(k, _)| *k == "src").map(|(_, v)| v) {
                Some(Value::List(l)) => l
                    .iter()
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => panic!("out entry not a string: {other:?}"),
                    })
                    .collect::<Vec<_>>(),
                other => panic!("src group missing: {other:?}"),
            },
            other => panic!("out not a map: {other:?}"),
        };
        for expected in ["only_windows.go", "elsewhere.go", "main.go"] {
            assert!(
                out.iter().any(|f| f == expected),
                "{expected} must be a fixable output: {out:?}"
            );
        }
        // Each path is declared exactly once.
        let mut sorted = out.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            out.len(),
            "duplicate in_place claims: {out:?}"
        );
        // One source for each output.
        assert_eq!(dep_group(&resp.target_spec, "").len(), out.len());
    }

    /// A string config value of a spec.
    fn config_str(spec: &hplugin::provider::TargetSpec, key: &str) -> String {
        match spec.config.get(key) {
            Some(Value::String(s)) => s.clone(),
            other => panic!("{key} not a string: {other:?}"),
        }
    }

    /// The `report_builds` of a gate or fixer spec.
    fn report_builds_of(spec: &hplugin::provider::TargetSpec) -> Vec<String> {
        config_strs(spec, "report_builds")
    }

    /// Every dep of every group of a spec.
    fn all_deps(spec: &hplugin::provider::TargetSpec) -> Vec<String> {
        match spec.config.get("deps").expect("deps") {
            Value::Map(m) => m
                .values()
                .flat_map(|v| match v {
                    Value::List(l) => l
                        .iter()
                        .filter_map(|x| match x {
                            Value::String(s) => Some(s.clone()),
                            _ => None,
                        })
                        .collect(),
                    _ => vec![],
                })
                .collect(),
            other => panic!("deps not a map: {other:?}"),
        }
    }

    /// The basenames of a dep group's source addrs.
    fn src_basenames(spec: &hplugin::provider::TargetSpec) -> Vec<String> {
        let mut names: Vec<String> = dep_group(spec, "")
            .iter()
            .map(|s| {
                s.rsplit(['/', ':', '='])
                    .find(|p| p.ends_with(".go"))
                    .unwrap_or(s)
                    .to_string()
            })
            .collect();
        names.sort();
        names
    }

    /// A package with in-package and external tests has three lint units per
    /// build. All three have the same build key, so the gate can drop the plain
    /// report of a build that has a test report.
    #[tokio::test]
    async fn test_lint_check_reads_every_lint_unit_of_a_build() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        for name in ["lint-check", "lint", LINT_INSPECT_TARGET] {
            let resp = provider_get(&p, make_bare_addr("pkgb", name))
                .await
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            let reports = dep_group(&resp.target_spec, "report");
            for unit in ["_lint-analyze", "_lint-analyze-test", "_lint-analyze-xtest"] {
                assert_eq!(
                    reports
                        .iter()
                        .filter(|r| r.contains(&format!(":{unit}@")) && r.ends_with("|report"))
                        .count(),
                    1,
                    "{name} must read {unit}'s report once: {reports:?}"
                );
            }
            assert_eq!(reports.len(), 3, "{name}: {reports:?}");
            let builds = report_builds_of(&resp.target_spec);
            assert_eq!(builds.len(), 3, "{name}: one build per report: {builds:?}");
            assert!(
                builds.iter().all(|b| b == &builds[0]),
                "{name}: the units of one build share its key: {builds:?}"
            );
        }
        // A package with no tests has its plain unit alone.
        let resp = provider_get(&p, make_bare_addr("pkga", "lint-check"))
            .await
            .unwrap();
        let reports = dep_group(&resp.target_spec, "report");
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert!(reports[0].contains(":_lint-analyze@"), "{reports:?}");
    }

    /// A race build has no lint, because golangci-lint lints the ordinary build
    /// only. Every lint target with `race=1` is not found, and the same target of
    /// the ordinary build resolves.
    #[tokio::test]
    async fn test_no_lint_targets_under_race() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let race_args = VariantRef::new("host", "").with_race(true).to_args();
        let units = ["_lint-analyze", "_lint-analyze-test", "_lint-analyze-xtest"];
        for unit in units {
            provider_get(&p, make_addr("pkgb", unit))
                .await
                .unwrap_or_else(|e| panic!("{unit}: the ordinary build's unit exists: {e:?}"));
            let got = provider_get(
                &p,
                Addr::new(PkgBuf::from("pkgb"), unit.to_string(), race_args.clone()),
            )
            .await;
            assert!(
                matches!(got, Err(GetError::NotFound)),
                "{unit}@race=1 must not be found, got {:?}",
                got.map(|r| r.target_spec.driver)
            );
        }
        let race_only =
            std::collections::BTreeMap::from([(factors::RACE_ARG.to_string(), "1".to_string())]);
        for name in VARIANT_AGGREGATE_TARGET_NAMES {
            provider_get(&p, make_bare_addr("pkgb", name))
                .await
                .unwrap_or_else(|e| panic!("{name}: the bare target exists: {e:?}"));
            let got = provider_get(
                &p,
                Addr::new(PkgBuf::from("pkgb"), name.to_string(), race_only.clone()),
            )
            .await;
            assert!(
                matches!(got, Err(GetError::NotFound)),
                "{name}@race=1 must not be found, got {:?}",
                got.map(|r| r.target_spec.driver)
            );
        }

        // The facts targets too: an unlinted package's `_lint-facts` and the
        // standard library's, on any OS (race needs cgo on linux only).
        let unlinted = copy_fixture("with_dep");
        let p = provider_with_govet(unlinted.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let platform = |goos: &str, goarch: &str| {
            Value::Map(HashMap::from([
                ("goos".to_string(), Value::String(goos.to_string())),
                ("goarch".to_string(), Value::String(goarch.to_string())),
            ]))
        };
        let variants = State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: HashMap::from([(
                "variants".to_string(),
                Value::Map(HashMap::from([
                    ("linux".to_string(), platform("linux", "amd64")),
                    ("darwin".to_string(), platform("darwin", "arm64")),
                ])),
            )]),
        };
        for v in ["linux", "darwin"] {
            for race in [false, true] {
                let args = VariantRef::new(v, "").with_race(race).to_args();
                for addr in [
                    Addr::new(PkgBuf::from("lib"), "_lint-facts".to_string(), args.clone()),
                    crate::plugingo::driver_lint_std_facts::std_facts_addr(args),
                ] {
                    let req = GetRequest {
                        states: vec![variants.clone()],
                        ..make_get_req(addr.clone(), unlinted.path())
                    };
                    let got = p.get(req, &StdCancellationToken::new()).await;
                    if race {
                        assert!(
                            matches!(got, Err(GetError::NotFound)),
                            "{} must not be found, got {:?}",
                            addr.format(),
                            got.map(|r| r.target_spec.driver)
                        );
                    } else {
                        got.unwrap_or_else(|e| panic!("{} exists: {e:?}", addr.format()));
                    }
                }
            }
        }
    }

    /// The fixer stages the test units' files too, or it could not fix a
    /// `_test.go` file.
    #[tokio::test]
    async fn test_lint_fix_sources_include_test_files() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let resp = provider_get(&p, make_bare_addr("pkgb", "lint"))
            .await
            .unwrap();
        let out = match resp.target_spec.config.get("out") {
            Some(Value::Map(m)) => match m.get("src") {
                Some(Value::List(l)) => l
                    .iter()
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => panic!("src entry not a string: {other:?}"),
                    })
                    .collect::<Vec<_>>(),
                other => panic!("src not a list: {other:?}"),
            },
            other => panic!("out not a map: {other:?}"),
        };
        assert_eq!(
            out,
            ["pkgb.go", "pkgb_test.go", "pkgb_xtest_test.go"],
            "the fixer declares every unit's files"
        );
        assert_eq!(src_basenames(&resp.target_spec), out);
    }

    /// A module's config is read once per request for all of its analyze
    /// targets, concurrent lookups included. It is read again after an edit
    /// during the request, and in the next request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lint_staging_reads_the_config_once_per_request() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let ctoken = StdCancellationToken::new();
        let get = |pkg: &'static str, name: &'static str, request: &'static str| {
            let mut req = make_get_req(make_addr(pkg, name), sandbox.path());
            req.request_id = request.to_string();
            let (p, ctoken) = (&p, &ctoken);
            async move {
                p.get(req, ctoken)
                    .await
                    .unwrap_or_else(|e| panic!("{pkg}:{name}: {e:?}"))
            }
        };
        let reads = || {
            p.inner
                .memos()
                .lint_staging
                .reads
                .load(std::sync::atomic::Ordering::Relaxed)
        };

        futures::future::join_all([
            get("pkgb", "_lint-analyze", "r1"),
            get("pkgb", "_lint-analyze-test", "r1"),
            get("pkgb", "_lint-analyze-xtest", "r1"),
            get("pkga", "_lint-analyze", "r1"),
        ])
        .await;
        get("pkgb", "_lint-analyze", "r1").await;
        assert_eq!(reads(), 1, "one read for the module's analyze targets");

        std::fs::write(
            sandbox.path().join(".golangci.yml"),
            "linters:\n  default: standard\n# edited\n",
        )
        .unwrap();
        get("pkgb", "_lint-analyze", "r1").await;
        get("pkga", "_lint-analyze", "r1").await;
        assert_eq!(reads(), 2, "an edit mid-request is read again, once");

        get("pkgb", "_lint-analyze", "r2").await;
        get("pkga", "_lint-analyze", "r2").await;
        assert_eq!(reads(), 3, "the next request reads it again, once");
    }

    /// The test unit lints the package with its in-package tests, against the
    /// archives `build_test_lib` compiles with. The plain unit has only the
    /// package's own files, so tests do not change its facts.
    #[tokio::test]
    async fn test_lint_analyze_test_unit_spec() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);

        let test = provider_get(&p, make_addr("pkgb", "_lint-analyze-test"))
            .await
            .unwrap();
        assert_eq!(test.target_spec.driver, "go.lint");
        assert_eq!(config_str(&test.target_spec, "variant"), "test");
        assert_eq!(
            config_str(&test.target_spec, "import_path"),
            "example.com/with_test_cycle/pkgb"
        );
        assert_eq!(
            src_basenames(&test.target_spec),
            ["pkgb.go", "pkgb_test.go"]
        );

        let plain = provider_get(&p, make_addr("pkgb", "_lint-analyze"))
            .await
            .unwrap();
        assert_eq!(config_str(&plain.target_spec, "variant"), "plain");
        // The module's `go` directive, never `gotool`.
        assert_eq!(config_str(&plain.target_spec, "module_go_version"), "1.21");
        assert_eq!(config_str(&test.target_spec, "module_go_version"), "1.21");
        assert_eq!(config_str(&plain.target_spec, "run_go"), "go1.21");
        assert_eq!(src_basenames(&plain.target_spec), ["pkgb.go"]);
        let out = match plain.target_spec.config.get("out") {
            Some(Value::Map(m)) => m.keys().cloned().collect::<std::collections::BTreeSet<_>>(),
            other => panic!("out not a map: {other:?}"),
        };
        assert!(
            out.contains("facts"),
            "the plain unit still writes facts: {out:?}"
        );

        // A package with no tests has no test units.
        for name in ["_lint-analyze-test", "_lint-analyze-xtest"] {
            assert!(
                matches!(
                    provider_get(&p, make_addr("pkga", name)).await,
                    Err(GetError::NotFound)
                ),
                "pkga has no {name}"
            );
        }
    }

    /// The external test package `P_test` sees what an `export_test.go` exports,
    /// as in `go vet`: it reads P's types and facts from P's test unit. It does
    /// so in the xtest cycle of this fixture too, where `build_xtest_lib` keeps
    /// the plain P. An import that itself imports P (pkga) keeps the types and
    /// facts of its plain unit.
    #[tokio::test]
    async fn test_lint_analyze_xtest_unit_spec() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let resp = provider_get(&p, make_addr("pkgb", "_lint-analyze-xtest"))
            .await
            .unwrap();
        let spec = &resp.target_spec;
        assert_eq!(config_str(spec, "variant"), "xtest");
        assert_eq!(
            config_str(spec, "import_path"),
            "example.com/with_test_cycle/pkgb_test"
        );
        assert_eq!(src_basenames(spec), ["pkgb_xtest_test.go"]);
        let deps = all_deps(spec);
        assert!(
            deps.iter()
                .any(|d| d.contains("pkgb:_lint-analyze-test@") && d.ends_with("|facts")),
            "P's types and facts come from its test unit: {deps:?}"
        );
        assert!(
            !deps.iter().any(|d| d.contains("pkgb:_lint-analyze@")),
            "P's plain unit is not imported beside it: {deps:?}"
        );
        assert!(
            deps.iter()
                .any(|d| d.contains("pkga:_lint-analyze@") && d.ends_with("|facts")),
            "an import of P keeps its plain unit's types and facts: {deps:?}"
        );
        assert!(
            !deps
                .iter()
                .any(|d| d.contains("pkgb:build_") || d.contains("pkga:build_")),
            "neither is compiled for the lint: {deps:?}"
        );

        // Without in-package tests, P's test variant is its plain package.
        let sandbox = copy_fixture("with_test_cycle");
        enable_golangci(sandbox.path());
        std::fs::remove_file(sandbox.path().join("pkgb/pkgb_test.go")).unwrap();
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let resp = provider_get(&p, make_addr("pkgb", "_lint-analyze-xtest"))
            .await
            .unwrap();
        let deps = all_deps(&resp.target_spec);
        assert!(
            deps.iter()
                .any(|d| d.contains("pkgb:_lint-analyze@") && d.ends_with("|facts")),
            "P's types and facts come from its plain unit: {deps:?}"
        );
    }

    /// A test-only package has no plain unit, so only its test units are linted.
    /// Its external test package reads P's types and facts from the test unit.
    #[tokio::test]
    async fn test_lint_units_of_a_test_only_package() {
        require_go!();
        let sandbox = copy_fixture("test_xtest_only");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let resp = provider_get(&p, make_bare_addr("pkg", "lint-check"))
            .await
            .unwrap();
        let reports = dep_group(&resp.target_spec, "report");
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert!(reports.iter().any(|r| r.contains(":_lint-analyze-test@")));
        assert!(reports.iter().any(|r| r.contains(":_lint-analyze-xtest@")));

        let xtest = provider_get(&p, make_addr("pkg", "_lint-analyze-xtest"))
            .await
            .unwrap();
        let deps = all_deps(&xtest.target_spec);
        assert!(
            deps.iter()
                .any(|d| d.contains("pkg:_lint-analyze-test@") && d.ends_with("|facts")),
            "P's types and facts come from its test unit: {deps:?}"
        );
    }

    /// `test = False` also removes the test units, so the gate reads the plain
    /// unit alone.
    #[tokio::test]
    async fn test_lint_without_tests_when_tests_are_off() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let states = vec![host_variant_state(), state_with_test_skip("pkgb", true)];
        let resp =
            provider_get_with_states(&p, make_bare_addr("pkgb", "lint-check"), states.clone())
                .await
                .unwrap();
        let reports = dep_group(&resp.target_spec, "report");
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert!(reports[0].contains(":_lint-analyze@"), "{reports:?}");
        assert!(matches!(
            provider_get_with_states(&p, make_addr("pkgb", "_lint-analyze-test"), states).await,
            Err(GetError::NotFound)
        ));
    }

    /// `lint@v=NAME` names no target. It is not found, not an error, so that gc
    /// can delete the cache entries of such an address.
    #[tokio::test]
    async fn test_lint_rejects_a_variant_arg() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);

        for name in ["lint", "lint-check", LINT_INSPECT_TARGET] {
            match provider_get(&p, make_addr("cmd", name)).await {
                Err(GetError::NotFound) => {}
                Err(other) => panic!("expected NotFound for {name}, got {other:?}"),
                Ok(_) => panic!("a variant arg on {name} must be rejected"),
            }
        }
    }

    /// Linting is first-party only: a third-party or standard-library
    /// package has no gate, fixer or `lint-inspect`, even in a module that
    /// opts in with a golangci config.
    #[tokio::test]
    async fn test_lint_targets_not_found_outside_first_party() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        for pkg in [
            "@heph/go/thirdparty/example.com/x@v1.0.0",
            "@heph/go/std/fmt",
        ] {
            for name in ["lint-check", "lint", LINT_INSPECT_TARGET] {
                match provider_get(&p, make_bare_addr(pkg, name)).await {
                    Err(GetError::NotFound) => {}
                    Err(other) => panic!("expected NotFound for {pkg}:{name}, got {other:?}"),
                    Ok(_) => panic!("{pkg}:{name} must not resolve"),
                }
            }
        }
    }

    /// No user-facing lint or format target has a variant, so `list` gives one
    /// bare addr for each, however many variants a module declares. `format` does
    /// not depend on a variant. `lint-check` and `lint` aggregate the
    /// `_lint-analyze` units of all variants, which are internal and not listed.
    #[tokio::test]
    async fn list_emits_lint_and_format_once_and_variant_free() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);

        // Two variants: `host`, or no runnable target would be listed, and a
        // cross-compiled one.
        let cross = Value::Map(HashMap::from([
            ("goos".to_string(), Value::String("linux".into())),
            ("goarch".to_string(), Value::String("arm64".into())),
        ]));
        let host = Value::Map(HashMap::from([
            ("goos".to_string(), Value::String(current_goos())),
            ("goarch".to_string(), Value::String(current_goarch())),
        ]));
        let states = vec![State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: HashMap::from([(
                "variants".to_string(),
                Value::Map(HashMap::from([
                    ("host".to_string(), host),
                    ("cross".to_string(), cross),
                ])),
            )]),
        }];
        let req = ListRequest {
            request_id: "test".to_string(),
            package: PkgBuf::from("cmd"),
            states,
            executor: test_executor(&p.inner.workspace_root),
        };
        let addrs: Vec<Addr> = p
            .list(req, &StdCancellationToken::new())
            .await
            .unwrap()
            .map(|r| r.unwrap().addr)
            .collect();

        for name in ["format", "format-check", "lint", "lint-check"] {
            let listed: Vec<&Addr> = addrs.iter().filter(|a| a.name == name).collect();
            assert_eq!(
                listed.len(),
                1,
                "{name} must be listed once, not per variant: {listed:?}"
            );
            assert!(
                listed[0].args.is_empty(),
                "{name} must carry no variant args: {:?}",
                listed[0]
            );
        }
        // The analysis unit of a variant is internal: `lint-check` and `lint`
        // reach it as a dep.
        assert!(
            !addrs.iter().any(|a| a.name == "_lint-analyze"),
            "_lint-analyze must stay unlisted: {addrs:?}"
        );
        // `build` does have a variant, so it is listed once for each of the two
        // declared variants, and once bare for the host's.
        assert_eq!(
            addrs
                .iter()
                .filter(|a| a.name == "build" && !a.args.is_empty())
                .count(),
            2,
            "build must still be listed per variant: {addrs:?}"
        );
    }

    /// `format@v=NAME` names no target, so it is not found.
    #[tokio::test]
    async fn test_format_rejects_a_variant_arg() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);

        match provider_get(&p, make_addr("cmd", "format")).await {
            Err(GetError::NotFound) => {}
            Err(other) => panic!("expected NotFound, got {other:?}"),
            Ok(_) => panic!("a variant arg on format must be rejected"),
        }
    }

    // A module without a golangci config beside its go.mod has no lint or format
    // targets: `get` gives `NotFound` and `list` leaves them out. Its build and
    // test targets stay.
    #[tokio::test]
    async fn test_lint_targets_absent_without_golangci_config() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        // The fixture has no `.golangci.yml`.
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);

        for name in [
            "_lint-analyze",
            "lint-check",
            "lint",
            LINT_INSPECT_TARGET,
            "format-check",
            "format",
        ] {
            // Only the internal `_lint-analyze` unit has a variant.
            let addr = if name == "_lint-analyze" {
                make_addr("cmd", name)
            } else {
                make_bare_addr("cmd", name)
            };
            assert!(
                matches!(provider_get(&p, addr).await, Err(GetError::NotFound)),
                "{name} must be NotFound without a golangci config"
            );
        }

        let names = provider_list(&p, "cmd").await;
        for gated in ["lint-check", "lint", "format-check", "format"] {
            assert!(
                !names.iter().any(|n| n == gated),
                "{gated} must not be listed without a golangci config: {names:?}"
            );
        }
        // The non-lint targets are unaffected.
        assert!(
            names.iter().any(|n| n == "build_lib"),
            "build_lib must still be listed: {names:?}"
        );
    }

    // `provider_state(provider="go", lint=False)` opts a package out of the
    // user-facing lint targets, as `test=False` does for tests: `get` resolves
    // `lint-check`/`lint` to `NotFound` and `list` leaves them out.
    //
    // It does not remove `format` and `format-check`, which are not linting, or
    // the internal `_lint-analyze` unit: an importer that is still linted needs
    // its `lint.facts`.
    #[tokio::test]
    async fn test_lint_disabled_by_provider_state() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let states = vec![host_variant_state(), state_with_lint_skip("cmd", true)];

        for name in ["lint-check", "lint", LINT_INSPECT_TARGET] {
            assert!(
                matches!(
                    provider_get_with_states(&p, make_bare_addr("cmd", name), states.clone()).await,
                    Err(GetError::NotFound)
                ),
                "{name} must be NotFound with lint = False"
            );
        }

        // The formatters and the facts unit are untouched.
        provider_get_with_states(&p, make_bare_addr("cmd", "format-check"), states.clone())
            .await
            .expect("format-check survives lint = False");
        provider_get_with_states(&p, make_addr("cmd", "_lint-analyze"), states.clone())
            .await
            .expect("_lint-analyze survives lint = False (dependents need its facts)");

        let names = provider_list_with_states(&p, "cmd", states.clone()).await;
        for gated in ["lint-check", "lint"] {
            assert!(
                !names.iter().any(|n| n == gated),
                "{gated} must not be listed with lint = False: {names:?}"
            );
        }
        for kept in ["format-check", "format", "build_lib", "test"] {
            assert!(
                names.iter().any(|n| n == kept),
                "{kept} must still be listed with lint = False: {names:?}"
            );
        }

        // Only that package opts out: its sibling keeps its lint targets.
        provider_get_with_states(&p, make_bare_addr("lib", "lint-check"), states.clone())
            .await
            .expect("lint = False at `cmd` must not reach `lib`");
        let lib_names = provider_list_with_states(&p, "lib", states).await;
        assert!(
            lib_names.iter().any(|n| n == "lint-check"),
            "lib keeps lint-check: {lib_names:?}"
        );
    }

    /// `lint-inspect` resolves where `lint-check` does. It stages the heph-govet
    /// binary and the config beside the reports, and gets the module's path and
    /// `run.go`. It has no label and is not listed, so no selection runs it.
    #[tokio::test]
    async fn test_lint_inspect_resolves_unlisted() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        enable_golangci(sandbox.path());
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        let resp = provider_get(&p, make_bare_addr("cmd", LINT_INSPECT_TARGET))
            .await
            .expect("lint-inspect resolves where lint-check does");
        let spec = &resp.target_spec;
        assert_eq!(spec.driver, listed::DRIVER_LINT_INSPECT);
        assert!(spec.labels.is_empty(), "{:?}", spec.labels);
        assert_eq!(dep_group(spec, "govet_tool").len(), 1);
        assert_eq!(dep_group(spec, "config").len(), 1);
        assert!(!dep_group(spec, "report").is_empty());
        assert!(!config_str(spec, "module_path").is_empty());
        assert!(config_str(spec, "run_go").starts_with("go1."));
        let names = provider_list(&p, "cmd").await;
        assert!(
            !names.iter().any(|n| n == LINT_INSPECT_TARGET),
            "lint-inspect is never listed: {names:?}"
        );
    }

    #[tokio::test]
    async fn test_lint_enabled_by_golangci_yaml_extension() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        std::fs::write(
            sandbox.path().join(".golangci.yaml"),
            "linters:\n  default: standard\n",
        )
        .unwrap();
        let p = provider_with_govet(sandbox.path().to_path_buf(), GOVET_SOURCE_ADDR);
        provider_get(&p, make_bare_addr("cmd", "lint-check"))
            .await
            .expect("lint-check resolves with a .golangci.yaml");
        let names = provider_list(&p, "cmd").await;
        assert!(
            names.iter().any(|n| n == "lint-check"),
            "lint-check listed with .golangci.yaml: {names:?}"
        );
    }

    // Build constraints can exclude all Go files of an imported package. Here a
    // `//go:build` tag that is never set does, as a goos/goarch would. The
    // `build_lib` of that package is `NotFound`, and its *importer* must drop the
    // import. Without this, a query that reaches the importer fails with "read
    // _golist for …: no Go files in package …".
    #[tokio::test]
    async fn test_dep_constrained_importer_skips_unbuildable_dep() {
        require_go!();
        let sandbox = copy_fixture("dep_constrained");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();

        let lib_res = provider_get(&p, make_addr("lib", "build_lib")).await;
        assert!(
            matches!(lib_res, Err(GetError::NotFound)),
            "constraint-excluded lib must be NotFound"
        );

        let resp = provider_get(&p, make_addr("cmd", "build_lib"))
            .await
            .expect("cmd build_lib get_spec must succeed despite unbuildable dep");
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        let has_lib = deps.values().any(|v| match v {
            Value::List(items) => items
                .iter()
                .any(|it| matches!(it, Value::String(s) if s.contains("//lib:"))),
            _ => false,
        });
        assert!(
            !has_lib,
            "unbuildable lib must not appear in cmd deps: {:?}",
            deps
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_with_dep_cmd_build_is_main() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("cmd", "build")).await.unwrap();
        assert_eq!(resp.target_spec.driver, "go.link");
        // The main package is the positional argument, not an importcfg entry.
        let ips = link_import_paths(&resp.target_spec).await;
        assert!(
            !ips.contains(&"example.com/with_dep/cmd".to_string()),
            "{ips:?}"
        );
        assert!(
            matches!(resp.target_spec.config.get("main_import_path"), Some(Value::String(s)) if s == "example.com/with_dep/cmd"),
            "{:?}",
            resp.target_spec.config.get("main_import_path")
        );
        let out = match resp.target_spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        assert!(
            out.contains_key(""),
            "build out should have empty-string group: {:?}",
            out.keys().collect::<Vec<_>>()
        );
    }

    // ---- stdlib ----

    #[tokio::test]
    async fn test_stdlib_build_lib_driver() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("@heph/go/std/fmt", "build_lib"))
            .await
            .unwrap();
        assert_eq!(resp.target_spec.driver, "bash");
    }

    #[tokio::test]
    async fn test_stdlib_build_returns_not_found() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let result = provider_get(&p, make_addr("@heph/go/std/fmt", "build")).await;
        assert!(matches!(result, Err(GetError::NotFound)));
    }

    // ---- with_test ----

    #[tokio::test]
    async fn test_with_test_build_test_exists() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "build_test"))
            .await
            .unwrap();
        assert_eq!(resp.target_spec.driver, "go.link");
        let out = match resp.target_spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        assert!(out.contains_key("bin"));
    }

    #[tokio::test]
    async fn test_with_test_test_deps_on_build_test() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "test")).await.unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        assert!(deps.contains_key("bin"));
        let bin_dep = match deps.get("bin").unwrap() {
            Value::List(v) => v,
            _ => panic!(),
        };
        let dep_str = match &bin_dep[0] {
            Value::String(s) => s,
            _ => panic!(),
        };
        assert!(
            dep_str.contains("build_test"),
            "dep should reference build_test: {}",
            dep_str
        );
    }

    // ---- the runner reaches every generated target ----

    fn spec_with(driver: &str, cfg: &[(&str, Value)]) -> hplugin::provider::TargetSpec {
        let mut config: HashMap<String, Value> = HashMap::new();
        for (k, v) in cfg {
            config.insert((*k).to_string(), v.clone());
        }
        hplugin::provider::TargetSpec {
            addr: Default::default(),
            driver: driver.to_string(),
            config,
            ..Default::default()
        }
    }

    fn provider_with_runner(runner: Option<&str>) -> Arc<ProviderInner> {
        let p = Provider::with_config(
            std::path::PathBuf::from("/ws"),
            Config {
                go_version: toolchain::HOST.to_string(),
                runner: runner.map(str::to_string),
                ..Default::default()
            },
            tokio::runtime::Handle::current(),
        )
        .expect("provider");
        Arc::clone(&p.inner)
    }

    /// `//@heph/go/toolchain/host:go` is the host toolchain target. It is served
    /// before any package is decoded, and takes the plugin's runner like every Go
    /// target.
    #[tokio::test]
    async fn host_toolchain_target_is_synthesized_under_the_plugin_runner() {
        let p = Provider::with_config(
            std::path::PathBuf::from("/ws"),
            Config {
                go_version: toolchain::HOST.to_string(),
                runner: Some("//tools/devenv:runner".to_string()),
                ..Default::default()
            },
            tokio::runtime::Handle::current(),
        )
        .expect("provider");
        let resp = provider_get(&p, toolchain::host_toolchain_addr())
            .await
            .expect("host toolchain resolves");
        assert_eq!(resp.target_spec.driver, toolchain::HOST_TOOLCHAIN_DRIVER);
        assert_eq!(
            resp.target_spec.config.get("runner"),
            Some(&Value::String("//tools/devenv:runner".to_string()))
        );
        assert!(resp.target_spec.labels.iter().any(|l| l == "go-toolchain"));
    }

    /// The host toolchain has one address. Args would name a second target with
    /// the same spec, so they are refused, and the error names the address.
    #[tokio::test]
    async fn host_toolchain_target_refuses_args() {
        let p = Provider::with_config(
            std::path::PathBuf::from("/ws"),
            Config {
                go_version: toolchain::HOST.to_string(),
                ..Default::default()
            },
            tokio::runtime::Handle::current(),
        )
        .expect("provider");
        let host = toolchain::host_toolchain_addr();
        let with_args = Addr::new(
            host.package.clone(),
            host.name.clone(),
            [("os".to_string(), "linux".to_string())]
                .into_iter()
                .collect(),
        );
        let err = match provider_get(&p, with_args.clone()).await {
            Ok(_) => panic!("{} resolved", with_args.format()),
            Err(GetError::Other(e)) => format!("{e:#}"),
            Err(e) => panic!("{e:?}"),
        };
        assert!(err.contains("takes no args"), "{err}");
        assert!(err.contains(&host.format()), "{err}");
    }

    /// The probe is served from its address alone. It keeps the consumer's
    /// runner, and never takes the plugin's.
    #[tokio::test]
    async fn probe_target_keeps_the_consumers_runner() {
        let p = Provider::with_config(
            std::path::PathBuf::from("/ws"),
            Config {
                go_version: toolchain::HOST.to_string(),
                runner: Some("//tools/devenv:runner".to_string()),
                ..Default::default()
            },
            tokio::runtime::Handle::current(),
        )
        .expect("provider");
        let probe = toolchain_probe_addr("//tc:go", Some("local"), &PkgBuf::from("app"))
            .expect("addr")
            .expect("target mode has a probe");
        let resp = provider_get(&p, probe).await.expect("probe resolves");
        assert_eq!(resp.target_spec.driver, toolchain_probe::PROBE_DRIVER);
        assert_eq!(
            resp.target_spec.config.get("runner"),
            Some(&Value::String("local".to_string()))
        );
        assert_eq!(
            resp.target_spec.config.get("tool"),
            Some(&Value::String("//tc:go".to_string()))
        );
    }

    /// Pinned mode has no probe. Host and target mode have one per toolchain and
    /// effective runner, and every spelling of a pair names the same probe.
    #[test]
    fn probe_address_follows_toolchain_and_runner() {
        let pkg = PkgBuf::from("app");
        assert_eq!(
            toolchain_probe_addr("1.27.4", Some("//r:r"), &pkg).expect("pinned"),
            None
        );
        let addr = |gotool: &str, runner: Option<&str>| {
            toolchain_probe_addr(gotool, runner, &pkg)
                .expect("addr")
                .expect("a probe")
                .format()
        };
        assert_eq!(
            addr("host", None),
            toolchain_probe::probe_addr(&toolchain::host_toolchain_addr(), None).format()
        );
        assert_eq!(addr("host", None), addr("host", Some("local")));
        assert_eq!(addr("host", None), addr("host", Some("")));
        assert_eq!(addr("//app:r", None), addr("//app:r", None));
        assert_eq!(
            addr("//tc:go", Some(":runner")),
            addr("//tc:go", Some("//app:runner")),
            "a relative runner resolves against the consumer's package"
        );
        assert_ne!(addr("//tc:go", None), addr("//tc:go", Some("//app:runner")));
        assert_ne!(addr("//tc:go", None), addr("//other:go", None));
        assert!(
            toolchain_probe::is_probe(
                &hmodel::htaddr::parse_addr(&addr("//tc:go", Some("//app:runner"))).expect("parse")
            ),
            "the formatted probe parses back to a probe"
        );
    }

    /// The plugin runner the probe tests configure, and the same runner under
    /// another address.
    const PLUGIN_RUNNER: &str = "//tools/devenv:runner";
    const RENAMED_RUNNER: &str = "//tools/env:runner";

    /// The three toolchain modes: pinned (a tree), host and target (launchers).
    const PINNED: &str = toolchain::DEFAULT_GO_VERSION;
    const TARGET_TOOLCHAIN: &str = "//tc:go";

    /// `with_dep` plus a required module, so one workspace has a target of
    /// every probe-consuming driver.
    fn probe_fixture() -> tempfile::TempDir {
        let sandbox = copy_fixture("with_dep");
        // gocritic reads GOROOT, so the analyze targets stage the toolchain.
        std::fs::write(
            sandbox.path().join(".golangci.yml"),
            "version: \"2\"\nlinters:\n  enable: [gocritic]\n",
        )
        .expect("write .golangci.yml");
        let go_mod = sandbox.path().join("go.mod");
        let mut text = std::fs::read_to_string(&go_mod).expect("read go.mod");
        text.push_str("\nrequire example.com/x v1.0.0\n");
        std::fs::write(&go_mod, text).expect("write go.mod");
        sandbox
    }

    /// One spec of each driver in [`PROBE_CONSUMER_DRIVERS`], as the provider
    /// serves it for toolchain `go_version` under the plugin `runner`.
    async fn managed_specs(
        root: &Path,
        go_version: &str,
        runner: Option<&str>,
    ) -> Vec<hplugin::provider::TargetSpec> {
        let p = Provider::with_config(
            root.to_path_buf(),
            Config {
                go_version: go_version.to_string(),
                runner: runner.map(str::to_string),
                ..Default::default()
            },
            test_runtime(),
        )
        .expect("provider");
        let mut specs = Vec::new();
        for addr in [
            make_addr("lib", "_golist"),
            make_addr("lib", "build_lib"),
            make_addr("cmd", "build"),
            make_bare_addr("@heph/go/thirdparty/example.com/x@v1.0.0", "download"),
            // The standard library's facts read the GOROOT's sources.
            make_addr(crate::plugingo::target_std::STD_PKG, "_lint-facts"),
            // An analyze target whose config enables gocritic.
            make_addr("lib", "_lint-analyze"),
        ] {
            let resp = provider_get(&p, addr.clone())
                .await
                .unwrap_or_else(|e| panic!("{}: {e:?}", addr.format()));
            specs.push(resp.target_spec);
        }
        let drivers: std::collections::BTreeSet<_> =
            specs.iter().map(|s| s.driver.as_str()).collect();
        assert_eq!(
            drivers,
            PROBE_CONSUMER_DRIVERS.iter().copied().collect(),
            "one spec of each probe consumer"
        );
        specs
    }

    /// The probe a spec reads: its `toolchain_probe` must be exactly one
    /// `${runtime_read://…}`, the unhashed kind.
    fn probe_ref(spec: &hplugin::provider::TargetSpec) -> Option<Addr> {
        spec.config
            .get("toolchain_probe")
            .map(|v| parse_probe_ref(v, &spec.addr.package))
    }

    fn parse_probe_ref(value: &Value, pkg: &PkgBuf) -> Addr {
        let Value::String(raw) = value else {
            panic!("toolchain_probe not a string: {value:?}");
        };
        let r = hcore::template::first_deferred_ref(raw).expect("a reference");
        assert_eq!(r.kind, Some(hcore::template::RUNTIME_READ_KIND), "{raw}");
        assert_eq!(r.raw, raw, "the field is the reference alone");
        let addr = hplugin::driver::TargetAddr::parse(r.arg, pkg)
            .expect("probe addr")
            .r#ref;
        assert!(toolchain_probe::is_probe(&addr), "{raw}");
        addr
    }

    /// Parse a managed spec with the plugin's own driver, whose default runner
    /// is the plugin `runner`.
    async fn parse_managed(
        spec: hplugin::provider::TargetSpec,
        runner: Option<&str>,
    ) -> hplugin::driver::targetdef::TargetDef {
        let ct = StdCancellationToken::new();
        for d in crate::plugingo::managed_drivers(runner.map(str::to_string)) {
            let name = d
                .config(hplugin::driver::ConfigRequest {})
                .expect("config")
                .name;
            if spec.driver.strip_prefix("go.") == Some(name.as_str()) {
                let addr = spec.addr.format();
                return d
                    .parse(
                        hplugin::driver::ParseRequest {
                            request_id: "t".to_string(),
                            target_spec: Arc::new(spec),
                        },
                        &ct,
                    )
                    .await
                    .unwrap_or_else(|e| panic!("parse {addr}: {e:#}"))
                    .target_def;
            }
        }
        panic!("no driver {}", spec.driver);
    }

    /// The address of the one input `def` takes with `origin`, if any.
    fn input_addr(def: &hplugin::driver::targetdef::TargetDef, origin: &str) -> Option<String> {
        let mut found = def.inputs.iter().filter(|i| i.origin_id == origin);
        let input = found.next()?;
        assert!(found.next().is_none(), "one {origin} input");
        Some(input.r#ref.r#ref.format())
    }

    /// In host and target mode, every managed spec reads the probe of its
    /// toolchain, as a runtime read. In pinned mode there is no probe to read.
    #[tokio::test]
    async fn probe_target_is_a_dep_only_for_launcher_modes() {
        require_go!();
        let sandbox = probe_fixture();
        for spec in managed_specs(sandbox.path(), PINNED, None).await {
            assert_eq!(
                probe_ref(&spec),
                None,
                "{}: a tree has no probe",
                spec.driver
            );
        }
        for gotool in [toolchain::HOST, TARGET_TOOLCHAIN] {
            let expected =
                toolchain_probe::probe_addr(&toolchain_tool_addr(gotool).expect("tool addr"), None);
            for spec in managed_specs(sandbox.path(), gotool, None).await {
                assert_eq!(
                    probe_ref(&spec),
                    Some(expected.clone()),
                    "{gotool}: {}",
                    spec.driver
                );
            }
        }
    }

    /// The read of a probe is unhashed. That is correct only if the probe's key
    /// comes from inputs that the consumer has too: its toolchain tool and its
    /// effective runner. This must hold in host and target mode, with and without
    /// a plugin runner, and for a target that names its own runner.
    #[tokio::test]
    async fn probe_reference_is_a_subset_of_the_consumers_inputs() {
        require_go!();
        let sandbox = probe_fixture();
        async fn check(spec: hplugin::provider::TargetSpec, plugin_runner: Option<&str>) {
            let what = format!("{} under {plugin_runner:?}", spec.driver);
            let probe = probe_ref(&spec).unwrap_or_else(|| panic!("{what}: reads no probe"));
            let def = parse_managed(spec, plugin_runner).await;
            let tool = input_addr(&def, toolchain::TOOLCHAIN_TOOL_ORIGIN)
                .unwrap_or_else(|| panic!("{what}: no tool input"));
            let runner = input_addr(&def, crate::plugingo::runner::RUNNER_ORIGIN)
                .unwrap_or_else(|| toolchain_probe::PROBE_LOCAL_RUNNER.to_string());
            assert_eq!(probe.args.get("tool"), Some(&tool), "{what}");
            assert_eq!(probe.args.get("runner"), Some(&runner), "{what}");
        }
        for gotool in [toolchain::HOST, TARGET_TOOLCHAIN] {
            for plugin_runner in [None, Some(PLUGIN_RUNNER)] {
                for spec in managed_specs(sandbox.path(), gotool, plugin_runner).await {
                    check(spec, plugin_runner).await;
                }
            }
            // A target's own runner wins over the plugin's.
            let inner = provider_with_runner(Some(PLUGIN_RUNNER));
            for own in ["local", "//tools/ci:runner", ":runner"] {
                for mut spec in managed_specs(sandbox.path(), gotool, None).await {
                    spec.config.remove("toolchain_probe");
                    spec.config
                        .insert("runner".to_string(), Value::String(own.to_string()));
                    inner.apply_runner(&mut spec);
                    apply_toolchain_probe(&mut spec).expect("probe");
                    check(spec, Some(PLUGIN_RUNNER)).await;
                }
            }
        }
        for spec in managed_specs(sandbox.path(), PINNED, Some(PLUGIN_RUNNER)).await {
            assert_eq!(probe_ref(&spec), None, "{}", spec.driver);
        }
    }

    /// Renaming the runner target changes the key of no Go target. The probe
    /// reference names the runner, and the runner is an input, but neither
    /// address reaches a def hash.
    #[tokio::test]
    async fn runner_address_is_in_no_go_def_hash() {
        require_go!();
        let sandbox = probe_fixture();
        for gotool in [PINNED, toolchain::HOST, TARGET_TOOLCHAIN] {
            let a = managed_specs(sandbox.path(), gotool, Some(PLUGIN_RUNNER)).await;
            let b = managed_specs(sandbox.path(), gotool, Some(RENAMED_RUNNER)).await;
            for (a, b) in a.into_iter().zip(b) {
                let what = format!("{gotool}: {}", a.driver);
                assert_ne!(a.config, b.config, "{what}: the specs name the runner");
                let a = parse_managed(a, Some(PLUGIN_RUNNER)).await;
                let b = parse_managed(b, Some(RENAMED_RUNNER)).await;
                assert_ne!(
                    input_addr(&a, crate::plugingo::runner::RUNNER_ORIGIN),
                    input_addr(&b, crate::plugingo::runner::RUNNER_ORIGIN),
                    "{what}"
                );
                assert_eq!(
                    a.hash, b.hash,
                    "{what}: the runner address is in no def hash"
                );
            }
        }
    }

    /// A bash target that this plugin generates runs in the environment too. If
    /// only some targets did, one build would use two toolchains.
    #[tokio::test]
    async fn a_generated_bash_target_gets_the_runner() {
        let inner = provider_with_runner(Some("//tools/devenv:runner"));
        let mut spec = spec_with("bash", &[]);
        inner.apply_runner(&mut spec);
        assert_eq!(
            spec.config.get("runner"),
            Some(&Value::String("//tools/devenv:runner".to_string()))
        );
    }

    #[tokio::test]
    async fn a_generated_go_download_target_gets_the_runner() {
        let inner = provider_with_runner(Some("//tools/devenv:runner"));
        let mut spec = spec_with("go.download", &[]);
        inner.apply_runner(&mut spec);
        assert_eq!(
            spec.config.get("runner"),
            Some(&Value::String("//tools/devenv:runner".to_string()))
        );
    }

    /// A key that a driver does not know is a parse error. `textfile` has no
    /// `runner`, so with one every generated textfile target would fail.
    #[tokio::test]
    async fn a_driver_without_a_runner_field_is_left_alone() {
        let inner = provider_with_runner(Some("//tools/devenv:runner"));
        for driver in ["textfile", "http_fetch", "go.toolchain", "go.testmain"] {
            let mut spec = spec_with(driver, &[]);
            inner.apply_runner(&mut spec);
            assert!(
                !spec.config.contains_key("runner"),
                "{driver} rejects unknown keys; giving it a runner is a parse error"
            );
        }
    }

    /// A runner already on the spec comes from something more specific:
    /// `provider_state(provider = "go", test = {"runner": ...})`, with which a
    /// package runs its tests somewhere other than its build.
    #[tokio::test]
    async fn a_more_specific_runner_is_not_overwritten() {
        let inner = provider_with_runner(Some("//tools/devenv:runner"));
        let mut spec = spec_with(
            "bash",
            &[("runner", Value::String("//tools/ci:runner".to_string()))],
        );
        inner.apply_runner(&mut spec);
        assert_eq!(
            spec.config.get("runner"),
            Some(&Value::String("//tools/ci:runner".to_string()))
        );
    }

    #[tokio::test]
    async fn no_configured_runner_changes_nothing() {
        let inner = provider_with_runner(None);
        let mut spec = spec_with("bash", &[]);
        inner.apply_runner(&mut spec);
        assert!(!spec.config.contains_key("runner"));
    }

    /// Under a runner, the host's `PATH` must not be passed through. A target's
    /// own environment wins over the runner's, so the host's `PATH` would select
    /// the host's `go` *inside* the runner's environment. The objects of the
    /// build would then come from two Go versions.
    #[tokio::test]
    async fn the_host_path_is_dropped_under_a_runner() {
        let inner = provider_with_runner(Some("//tools/devenv:runner"));
        let mut spec = spec_with(
            "bash",
            &[(
                "runtime_pass_env",
                Value::List(vec![
                    Value::String("PATH".to_string()),
                    Value::String("GOMODCACHE".to_string()),
                ]),
            )],
        );
        inner.apply_runner(&mut spec);
        let names = match spec.config.get("runtime_pass_env") {
            Some(Value::List(v)) => v.clone(),
            other => panic!("expected a list, got {other:?}"),
        };
        assert!(
            !names.contains(&Value::String("PATH".to_string())),
            "the host PATH selects the host toolchain inside the environment"
        );
        assert!(
            names.contains(&Value::String("GOMODCACHE".to_string())),
            "module-cache config is deliberately still shared with the host"
        );
    }

    /// Options a `from_options` test needs beyond the one under test: `gotool` is
    /// required, everything else is optional.
    fn opts_with(extra: &[(&str, &str)]) -> hplugin::config::Options {
        let mut opts = hplugin::config::Options::new();
        opts.insert(
            "gotool".to_string(),
            serde_yaml::Value::String(toolchain::HOST.to_string()),
        );
        for (k, v) in extra {
            opts.insert(
                (*k).to_string(),
                serde_yaml::Value::String((*v).to_string()),
            );
        }
        opts
    }

    fn cctool_from(opts: &hplugin::config::Options) -> String {
        let p = Provider::from_options(
            PathBuf::from("/nonexistent"),
            &WalkIgnore::default(),
            opts,
            Arc::new(CachedWalker::disabled()),
        )
        .expect("provider from options");
        p.inner.cctool.clone()
    }

    /// Without `cctool`, the host's `cc` is used through hostbin, as `gotool =
    /// "//@heph/bin:go"` does for the Go toolchain.
    #[test]
    fn cctool_defaults_to_hostbin() {
        assert_eq!(cctool_from(&opts_with(&[])), "//@heph/bin:cc");
    }

    /// `cctool` can be any target, so a workspace can supply a hermetic compiler
    /// instead of the host's.
    #[test]
    fn cctool_option_overrides_the_default() {
        let opts = opts_with(&[("cctool", "//toolchain:gcc")]);
        assert_eq!(cctool_from(&opts), "//toolchain:gcc");
    }

    /// A misspelled option must be rejected, not ignored. A misspelled `cctool`
    /// would otherwise silently use the host's compiler, and the build would not
    /// be hermetic.
    #[test]
    fn unknown_option_is_rejected() {
        let opts = opts_with(&[("cctoolz", "//toolchain:gcc")]);
        let msg = match Provider::from_options(
            PathBuf::from("/nonexistent"),
            &WalkIgnore::default(),
            &opts,
            Arc::new(CachedWalker::disabled()),
        ) {
            Ok(_) => String::new(),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            msg.contains("cctoolz"),
            "a misspelled option must be rejected by name (empty means it was \
             silently accepted); got: {msg}"
        );
    }

    /// `test_race@v=host` is what a user asks for. It must resolve, and its binary
    /// dep must be the *race* build of `build_test`: every address derived from it
    /// has `race=1`.
    #[tokio::test]
    async fn test_race_deps_on_the_race_flavour_of_build_test() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "test_race"))
            .await
            .unwrap();
        // The spec keeps the address the user asked for.
        assert_eq!(resp.target_spec.addr.name, "test_race");
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m.clone(),
            other => panic!("expected deps map: {other:?}"),
        };
        let bin = match deps.get("bin").unwrap() {
            Value::List(v) => match &v[0] {
                Value::String(s) => s.clone(),
                other => panic!("expected string: {other:?}"),
            },
            other => panic!("expected list: {other:?}"),
        };
        assert!(bin.contains("build_test"), "{bin}");
        assert!(
            bin.contains("race=1"),
            "the binary dep must be the race build, not the ordinary one: {bin}"
        );
    }

    /// The ordinary `test` target has no `race` arg anywhere, so race support
    /// changes neither its address nor any cache key below it.
    #[tokio::test]
    async fn ordinary_test_carries_no_race_arg() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "test")).await.unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m.clone(),
            other => panic!("expected deps map: {other:?}"),
        };
        let bin = match deps.get("bin").unwrap() {
            Value::List(v) => match &v[0] {
                Value::String(s) => s.clone(),
                other => panic!("expected string: {other:?}"),
            },
            other => panic!("expected list: {other:?}"),
        };
        assert!(!bin.contains("race"), "{bin}");
    }

    /// A link spec's importcfg entries (`import_paths`). First it checks that the
    /// `go.link` driver parses the spec: every entry then has exactly one archive
    /// in its lib group. So a test cannot take a group that the importcfg does
    /// not name for a package that is in the link.
    async fn link_import_paths(spec: &hplugin::provider::TargetSpec) -> Vec<String> {
        assert_eq!(spec.driver, listed::DRIVER_LINK);
        driver_link::parse_for_test(spec.clone())
            .await
            .unwrap_or_else(|e| panic!("go.link parses {}: {e:#}", spec.addr.format()));
        match spec.config.get("import_paths") {
            Some(Value::List(v)) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => panic!("import path not a string: {other:?}"),
                })
                .collect(),
            other => panic!("import_paths: {other:?}"),
        }
    }

    /// The race link must include `runtime/race`, which holds the TSan runtime. No
    /// package imports it: `go build -race` adds it, and so must the provider.
    /// Without it the link fails on undefined `__tsan_*` symbols.
    #[tokio::test]
    async fn race_build_test_link_includes_the_race_runtime() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let addr = Addr::new(
            PkgBuf::from("pkg"),
            "build_test".to_string(),
            VariantRef::new("host", "").with_race(true).to_args(),
        );
        let resp = provider_get(&p, addr).await.unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m.clone(),
            other => panic!("expected deps map: {other:?}"),
        };
        let group = crate::plugingo::addr_util::import_path_to_dep_group("runtime/race");
        assert!(
            deps.contains_key(&group),
            "race link must carry runtime/race: {:?}",
            deps.keys().collect::<Vec<_>>()
        );
        assert!(
            link_import_paths(&resp.target_spec)
                .await
                .contains(&"runtime/race".to_string()),
            "runtime/race must be an importcfg entry"
        );
        assert!(
            matches!(resp.target_spec.config.get("race"), Some(Value::Bool(true))),
            "a race test link passes -race"
        );
        // Every staged archive must be a race one, those of the stdlib too:
        // mixing instrumented and uninstrumented archives is a link error.
        for (name, value) in &deps {
            if let Value::List(v) = value {
                for entry in v {
                    if let Value::String(s) = entry {
                        assert!(s.contains("race=1"), "dep {name} is not a race build: {s}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn non_race_build_test_omits_the_race_runtime() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "build_test"))
            .await
            .unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m.clone(),
            other => panic!("expected deps map: {other:?}"),
        };
        let group = crate::plugingo::addr_util::import_path_to_dep_group("runtime/race");
        assert!(!deps.contains_key(&group));
        let ips = link_import_paths(&resp.target_spec).await;
        assert!(ips.contains(&"testing".to_string()), "{ips:?}");
        assert!(!ips.contains(&"runtime/race".to_string()), "{ips:?}");
        assert!(!resp.target_spec.config.contains_key("race"));
    }

    /// A `race` value other than `1` is rejected, not ignored. Without this, the
    /// test would run without the race detector and pass, and the user could not
    /// see that no race was looked for.
    #[tokio::test]
    async fn bogus_race_arg_is_rejected() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let addr = Addr::new(
            PkgBuf::from("pkg"),
            "test".to_string(),
            BTreeMap::from([
                ("v".to_string(), "host".to_string()),
                ("vp".to_string(), String::new()),
                ("race".to_string(), "true".to_string()),
            ]),
        );
        match provider_get(&p, addr).await {
            Err(GetError::Other(e)) => {
                let msg = format!("{e:#}");
                assert!(msg.contains("race"), "{msg}");
            }
            Err(GetError::NotFound) => panic!("expected an error for `race=true`, got NotFound"),
            Ok(_) => panic!("expected an error for `race=true`, got a spec"),
        }
    }

    // ---- debug tree ----

    /// `addr` in `variant`'s debug tree.
    fn debug_addr(package: &str, name: &str) -> Addr {
        Addr::new(
            PkgBuf::from(package),
            name.to_string(),
            VariantRef::new("host", "").with_debug(true).to_args(),
        )
    }

    /// A string list in a spec's config, `[]` when the key is absent.
    fn config_strs(spec: &hplugin::provider::TargetSpec, key: &str) -> Vec<String> {
        match spec.config.get(key) {
            None => vec![],
            Some(Value::List(v)) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => panic!("{key} entry not a string: {other:?}"),
                })
                .collect(),
            Some(other) => panic!("{key} not a list: {other:?}"),
        }
    }

    /// Every address a spec's deps name.
    fn dep_addrs(spec: &hplugin::provider::TargetSpec) -> Vec<String> {
        let Some(Value::Map(deps)) = spec.config.get("deps") else {
            panic!("deps not a map: {:?}", spec.config.get("deps"));
        };
        deps.values()
            .flat_map(|v| match v {
                Value::List(l) => l.clone(),
                other => vec![other.clone()],
            })
            .map(|v| match v {
                Value::String(s) => s,
                other => panic!("dep entry not a string: {other:?}"),
            })
            .collect()
    }

    /// `test_debug` runs the debug tree's binary, not `:test`'s: its `bin` dep
    /// is `build_test` with `debug=1`, and that of `:test` has no `debug`.
    #[tokio::test]
    async fn test_debug_runs_the_debug_tree_binary() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::with_config(
            sandbox.path().to_path_buf(),
            Config {
                dlv: Some("//tools:dlv".to_string()),
                ..Default::default()
            },
            test_runtime(),
        )
        .unwrap();
        for (name, binary) in [("test_debug", "build_test"), ("test", "build_test")] {
            let resp = provider_get(&p, make_addr("pkg", name)).await.unwrap();
            let bin = dep_group(&resp.target_spec, "bin");
            assert_eq!(bin.len(), 1, "{bin:?}");
            assert!(bin[0].contains(&format!(":{binary}@")), "{name}: {bin:?}");
            assert_eq!(
                bin[0].contains("debug=1"),
                name == "test_debug",
                "{name} runs the wrong binary: {bin:?}"
            );
        }
    }

    /// The debug link stages only debug archives, those of the standard library
    /// too, so an editor never steps into optimized code of a dependency.
    /// It also lists through the ordinary `_golist` targets
    /// ([`GoListTestExecutor`] refuses a debug one), and keeps DWARF.
    #[tokio::test]
    async fn debug_build_test_links_only_debug_archives() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, debug_addr("pkg", "build_test"))
            .await
            .unwrap();
        let deps = dep_addrs(&resp.target_spec);
        assert!(
            deps.iter()
                .any(|d| d.starts_with("//@heph/go/std/testing:")),
            "{deps:?}"
        );
        for dep in &deps {
            assert!(dep.contains("debug=1"), "not a debug archive: {dep}");
        }
        assert_eq!(
            config_strs(&resp.target_spec, "flags"),
            ["-s=false", "-w=false"]
        );
    }

    /// The debug tree compiles a first-party dependency with `-N -l`; the
    /// ordinary tree compiles it as the variant says.
    #[tokio::test]
    async fn debug_compile_of_a_dependency_carries_n_l() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let debug = provider_get(&p, debug_addr("lib", "build_lib"))
            .await
            .unwrap();
        assert_eq!(config_strs(&debug.target_spec, "gcflags"), ["-N", "-l"]);
        assert!(
            dep_addrs(&debug.target_spec)
                .iter()
                .filter(|d| d.contains("@heph/go/std/"))
                .all(|d| d.contains("debug=1")),
            "{:?}",
            dep_addrs(&debug.target_spec)
        );
        let plain = provider_get(&p, make_addr("lib", "build_lib"))
            .await
            .unwrap();
        assert!(config_strs(&plain.target_spec, "gcflags").is_empty());
    }

    /// The standard library is compiled with `-N -l` in the debug tree only:
    /// a std archive's `install` dep is the debug one, and that install passes
    /// `-gcflags=all=-N -l` to `go install std`.
    #[tokio::test]
    async fn debug_std_is_compiled_with_n_l() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let lib = provider_get(&p, debug_addr("@heph/go/std/fmt", "build_lib"))
            .await
            .unwrap();
        let install = dep_group(&lib.target_spec, target_std::STD_INSTALL_DEP_GROUP);
        assert_eq!(install.len(), 1, "{install:?}");
        assert!(install[0].contains("debug=1"), "{install:?}");

        let run_of = |spec: &hplugin::provider::TargetSpec| format!("{:?}", spec.config.get("run"));
        let debug = provider_get(&p, debug_addr(target_std::STD_PKG, "install"))
            .await
            .unwrap();
        assert!(
            run_of(&debug.target_spec).contains("-gcflags=all=-N -l"),
            "{}",
            run_of(&debug.target_spec)
        );
        let plain = provider_get(&p, make_addr(target_std::STD_PKG, "install"))
            .await
            .unwrap();
        assert!(
            !run_of(&plain.target_spec).contains("-gcflags"),
            "{}",
            run_of(&plain.target_spec)
        );
    }

    /// The host variant with `gcflags`.
    fn host_state_with_gcflags(gcflags: &[&str]) -> State {
        host_state_with_flags("gcflags", gcflags)
    }

    /// A host variant whose `key` (`gcflags`, `ldflags`) is `flags`.
    fn host_state_with_flags(key: &str, flags: &[&str]) -> State {
        let variant = Value::Map(HashMap::from([
            ("goos".to_string(), Value::String(current_goos())),
            ("goarch".to_string(), Value::String(current_goarch())),
            (
                key.to_string(),
                Value::List(
                    flags
                        .iter()
                        .map(|f| Value::String((*f).to_string()))
                        .collect(),
                ),
            ),
        ]));
        State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: HashMap::from([(
                "variants".to_string(),
                Value::Map(HashMap::from([("host".to_string(), variant)])),
            )]),
        }
    }

    /// The debug tree compiles with exactly `-N -l`, as `dlv test` does: the
    /// variant's own gcflags are replaced, not merged, so a variant's `-l=4`
    /// cannot turn the debug `-l` into another inlining level. The ordinary
    /// tree keeps the variant's gcflags as written.
    #[tokio::test]
    async fn debug_compile_replaces_the_variants_gcflags_with_n_l() {
        require_go!();
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        for variant in [&["-d=checkptr", "-l=4"][..], &["-N", "-l"], &["-l", "-B"]] {
            let states = vec![host_state_with_gcflags(variant)];
            let debug =
                provider_get_with_states(&p, debug_addr("lib", "build_lib"), states.clone())
                    .await
                    .unwrap();
            assert_eq!(
                config_strs(&debug.target_spec, "gcflags"),
                ["-N", "-l"],
                "{variant:?}"
            );
            let plain = provider_get_with_states(&p, make_addr("lib", "build_lib"), states)
                .await
                .unwrap();
            assert_eq!(
                config_strs(&plain.target_spec, "gcflags"),
                variant,
                "{variant:?}"
            );
        }
    }

    /// Under a variant that strips (`-s -w`), only the debug tree's test link
    /// overrides the flags, with `-s=false -w=false` after the variant's (the
    /// linker's last setting wins), so the binary delve runs keeps its DWARF.
    /// `:test`'s link takes the variant's ldflags exactly as written, so the
    /// debug tree does not change its key.
    #[tokio::test]
    async fn only_the_debug_tree_test_link_keeps_dwarf_under_a_stripping_variant() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let states = vec![host_state_with_flags(
            "ldflags",
            &["-s", "-w", "-X", "main.v=1"],
        )];
        let plain = provider_get_with_states(&p, make_addr("pkg", "build_test"), states.clone())
            .await
            .unwrap();
        assert_eq!(
            config_strs(&plain.target_spec, "flags"),
            ["-s", "-w", "-X", "main.v=1"]
        );
        let debug = provider_get_with_states(&p, debug_addr("pkg", "build_test"), states)
            .await
            .unwrap();
        assert_eq!(
            config_strs(&debug.target_spec, "flags"),
            ["-s", "-w", "-X", "main.v=1", "-s=false", "-w=false"]
        );
    }

    /// A spec as stable text: map keys sorted, the host's goos/goarch and the
    /// pinned Go release replaced, so the text is the same on every machine
    /// and across a Go bump.
    fn canonical_spec(spec: &hplugin::provider::TargetSpec) -> String {
        fn value(v: &Value, out: &mut String) {
            match v {
                Value::String(s) => out.push_str(&format!("{s:?}")),
                Value::Template(t) => out.push_str(&format!("{:?}", t.text())),
                Value::Bool(b) => out.push_str(&b.to_string()),
                Value::Int(i) => out.push_str(&i.to_string()),
                Value::Uint(u) => out.push_str(&u.to_string()),
                Value::Float(f) => out.push_str(&f.to_string()),
                Value::Null() => out.push_str("null"),
                Value::List(l) => {
                    out.push('[');
                    for x in l {
                        value(x, out);
                        out.push(',');
                    }
                    out.push(']');
                }
                Value::Map(m) => {
                    let mut keys: Vec<&String> = m.keys().collect();
                    keys.sort();
                    out.push('{');
                    for k in keys {
                        out.push_str(&format!("{k:?}:"));
                        value(&m[k], out);
                        out.push(',');
                    }
                    out.push('}');
                }
            }
        }
        let mut out = format!("{} {} {:?} ", spec.addr.format(), spec.driver, spec.labels);
        value(&Value::Map(spec.config.clone()), &mut out);
        let (goos, goarch) = (current_goos(), current_goarch());
        out.replace(&format!("{goos}_{goarch}"), "GOOS_GOARCH")
            .replace(&format!("arch={goarch},os={goos}"), "arch=GOARCH,os=GOOS")
            .replace(&format!("{goos:?}"), "\"GOOS\"")
            .replace(&format!("{goarch:?}"), "\"GOARCH\"")
            .replace(toolchain::DEFAULT_GO_VERSION, "GOVERSION")
    }

    /// The debug tree changes no byte of `:test` or of the ordinary tree under
    /// it. An arg, a gcflag or a config key of the debug tree in an ordinary spec
    /// changes the digest. The std packages that a test links differ between Go
    /// releases, so the test link is checked by address instead: no ordinary dep
    /// names the debug tree.
    #[tokio::test]
    async fn the_ordinary_test_tree_is_unchanged_by_the_debug_tree() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let mut text = String::new();
        for (package, name) in [
            ("pkg", "test"),
            ("pkg", "build_lib"),
            ("pkg", "_golist"),
            ("@heph/go/std/fmt", "build_lib"),
            (target_std::STD_PKG, "install"),
        ] {
            let resp = provider_get(&p, make_addr(package, name)).await.unwrap();
            text.push_str(&canonical_spec(&resp.target_spec));
            text.push('\n');
        }
        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(text.as_bytes()));
        // Any change to an ordinary spec changes this digest. Record it again
        // only for a change that is meant for the ordinary tree, never for one
        // that is meant for the debug tree.
        assert_eq!(
            digest, "27804bf7b2dfb1cbb4e966912c06e67fdd4f72cbd1b62ed3abc98ae652b78d4a",
            "the ordinary tree changed:\n{text}"
        );

        let link = provider_get(&p, make_addr("pkg", "build_test"))
            .await
            .unwrap();
        for dep in dep_addrs(&link.target_spec) {
            assert!(!dep.contains("debug=1"), "{dep}");
        }
    }

    /// A `debug` value other than `1` is an error, not an ordinary build.
    #[tokio::test]
    async fn bogus_debug_arg_is_rejected() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let mut args = VariantRef::new("host", "").to_args();
        args.insert(factors::DEBUG_ARG.to_string(), "true".to_string());
        let addr = Addr::new(PkgBuf::from("pkg"), "build_test".to_string(), args);
        match provider_get(&p, addr).await {
            Err(GetError::Other(e)) => assert!(format!("{e:#}").contains("debug"), "{e:#}"),
            Err(GetError::NotFound) => panic!("expected an error for `debug=true`, got NotFound"),
            Ok(_) => panic!("expected an error for `debug=true`, got a spec"),
        }
    }

    // ---- with_test_cycle ----
    // pkga imports pkgb. pkgb has internal tests, which cannot import pkga: Go
    // refuses the cycle. It also has external tests (`package pkgb_test`), which
    // do import pkga: Go allows that, because pkgb_test is another package.
    //
    // So the internal and the external tests are two binaries. One binary would
    // need two archives of P (pkgb): `build_test_lib` for the internal tests, and
    // the plain `build_lib` that pkga is compiled against. The linker takes one,
    // and refuses the other with a fingerprint mismatch.
    //
    // `build_test` (internal) does not include pkga. `build_xtest` (external)
    // uses the plain P everywhere: its testmain imports only P_test, never P.

    #[tokio::test]
    async fn test_with_test_cycle_build_test_uses_test_lib_for_p() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkgb", "build_test"))
            .await
            .unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        // The internal binary links pkgb's build_test_lib, not its build_lib.
        let pkgb_group = deps
            .iter()
            .find(|(k, _)| k.as_str() == "lib_example_com_with_test_cycle_pkgb")
            .map(|(_, v)| v)
            .expect("build_test deps must include pkgb's lib group");
        let pkgb_addr = match pkgb_group {
            Value::List(v) => match &v[0] {
                Value::String(s) => s.as_str(),
                _ => panic!("expected string"),
            },
            _ => panic!("expected list"),
        };
        assert!(
            pkgb_addr.contains("build_test_lib"),
            "pkgb in internal build_test must reference build_test_lib: got {}",
            pkgb_addr
        );
        assert!(
            link_import_paths(&resp.target_spec)
                .await
                .contains(&"example.com/with_test_cycle/pkgb".to_string()),
            "P is an importcfg entry of the internal test bin"
        );
    }

    #[tokio::test]
    async fn test_with_test_cycle_build_xtest_uses_normal_p_and_xtest_lib() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkgb", "build_xtest"))
            .await
            .unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        // pkgb (P) must be the plain build_lib, which build_xtest_lib is
        // compiled against. With build_test_lib the link would fail.
        let pkgb_group = deps
            .get("lib_example_com_with_test_cycle_pkgb")
            .expect("xtest bin must include pkgb's lib group");
        let pkgb_addr = match pkgb_group {
            Value::List(v) => match &v[0] {
                Value::String(s) => s.as_str(),
                _ => panic!(),
            },
            _ => panic!(),
        };
        assert!(
            pkgb_addr.contains("build_lib"),
            "pkgb in xtest bin must use build_lib (normal): got {}",
            pkgb_addr
        );
        assert!(
            !pkgb_addr.contains("build_test_lib"),
            "pkgb in xtest bin must NOT use build_test_lib: got {}",
            pkgb_addr
        );

        let pkgb_test_group = deps
            .get("lib_example_com_with_test_cycle_pkgb_test")
            .expect("xtest bin must include pkgb_test (xtest_lib) group");
        let pkgb_test_addr = match pkgb_test_group {
            Value::List(v) => match &v[0] {
                Value::String(s) => s.as_str(),
                _ => panic!(),
            },
            _ => panic!(),
        };
        assert!(
            pkgb_test_addr.contains("build_xtest_lib"),
            "pkgb_test must reference build_xtest_lib: got {}",
            pkgb_test_addr
        );

        // pkga (the import that makes the cycle) must be the plain build_lib.
        let pkga_group = deps
            .iter()
            .find(|(k, _)| k.contains("pkga"))
            .map(|(_, v)| v)
            .expect("xtest bin must include pkga");
        let pkga_addr = match pkga_group {
            Value::List(v) => match &v[0] {
                Value::String(s) => s.as_str(),
                _ => panic!(),
            },
            _ => panic!(),
        };
        assert!(
            !pkga_addr.contains("for_test_of"),
            "pkga must NOT carry for_test_of arg (split bin design): got {}",
            pkga_addr
        );
        assert!(
            !pkga_addr.contains("build_test_lib"),
            "pkga must use normal build_lib: got {}",
            pkga_addr
        );
        let ips = link_import_paths(&resp.target_spec).await;
        for ip in [
            "example.com/with_test_cycle/pkgb",
            "example.com/with_test_cycle/pkgb_test",
        ] {
            assert!(ips.contains(&ip.to_string()), "{ip} in {ips:?}");
        }
    }

    /// Every address string among a spec's `deps`.
    fn dep_addr_strings(spec: &hplugin::provider::TargetSpec) -> Vec<String> {
        let Some(Value::Map(deps)) = spec.config.get("deps") else {
            panic!("expected a deps map: {:?}", spec.config.get("deps"));
        };
        deps.values()
            .flat_map(|v| match v {
                Value::List(l) => l.clone(),
                other => vec![other.clone()],
            })
            .filter_map(|v| match v {
                Value::String(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    // An xtest of a package with in-package tests, and no xtest cycle, sees
    // P's test variant in both its compile and its link, as under `go test`:
    // an `export_test.go` is visible to it.
    #[tokio::test]
    async fn xtest_with_internal_tests_uses_test_lib_for_p() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        std::fs::write(
            sandbox.path().join("pkg/pkg_ext_test.go"),
            "package pkg_test\n\nimport (\n\t\"testing\"\n\n\t\"example.com/with_test/pkg\"\n)\n\n\
             func TestAddExt(t *testing.T) {\n\tif pkg.Add(1, 2) != 3 {\n\t\tt.Fatal(\"add\")\n\t}\n}\n",
        )
        .unwrap();
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        for name in ["build_xtest_lib", "build_xtest"] {
            let resp = provider_get(&p, make_addr("pkg", name)).await.unwrap();
            let addrs = dep_addr_strings(&resp.target_spec);
            assert!(
                addrs.iter().any(|a| a.starts_with("//pkg:build_test_lib")),
                "{name}: P must be build_test_lib: {addrs:?}"
            );
            assert!(
                !addrs.iter().any(|a| a.starts_with("//pkg:build_lib")),
                "{name}: P must not also be build_lib: {addrs:?}"
            );
        }
    }

    // In the xtest cycle, the xtest's compile uses the plain P. So does its link
    // (`test_with_test_cycle_build_xtest_uses_normal_p_and_xtest_lib`), and the
    // two must agree.
    #[tokio::test]
    async fn test_with_test_cycle_build_xtest_lib_uses_normal_p() {
        require_go!();
        let sandbox = copy_fixture("with_test_cycle");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkgb", "build_xtest_lib"))
            .await
            .unwrap();
        let addrs = dep_addr_strings(&resp.target_spec);
        assert!(
            addrs.iter().any(|a| a.starts_with("//pkgb:build_lib")),
            "P must be build_lib in the cycle: {addrs:?}"
        );
        assert!(
            !addrs.iter().any(|a| a.starts_with("//pkgb:build_test_lib")),
            "P must not be build_test_lib in the cycle: {addrs:?}"
        );
    }

    // ---- with_embed ----

    #[tokio::test]
    async fn test_with_embed_no_separate_embed_target() {
        // The `go.compile` driver resolves the embedcfg in-process.
        require_go!();
        let sandbox = copy_fixture("with_embed");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let result = provider_get(&p, make_addr("server", "embed")).await;
        assert!(matches!(result, Err(GetError::NotFound)));
    }

    // ---- factors ----

    #[tokio::test]
    async fn test_variant_factors_flow_to_compile_config() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        // The root variant `x` is linux/amd64, and the config of `build_lib@v=x`
        // must have those factors.
        let variant = Value::Map(HashMap::from([
            ("goos".to_string(), Value::String("linux".into())),
            ("goarch".to_string(), Value::String("amd64".into())),
        ]));
        let state = State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: HashMap::from([(
                "variants".to_string(),
                Value::Map(HashMap::from([("x".to_string(), variant)])),
            )]),
        };
        let addr = Addr::new(
            PkgBuf::from(""),
            "build_lib".to_string(),
            VariantRef::new("x", "").to_args(),
        );
        let req = GetRequest {
            request_id: "test".to_string(),
            addr,
            states: vec![state],
            executor: test_executor(sandbox.path()),
        };
        let resp = p.get(req, &StdCancellationToken::new()).await.unwrap();
        let cfg = &resp.target_spec.config;
        assert!(matches!(cfg.get("goos"), Some(Value::String(s)) if s == "linux"));
        assert!(matches!(cfg.get("goarch"), Some(Value::String(s)) if s == "amd64"));
    }

    // ---- with_embed ----

    #[tokio::test]
    async fn test_with_embed_build_lib_exists() {
        require_go!();
        let sandbox = copy_fixture("with_embed");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("server", "build_lib"))
            .await
            .unwrap();
        assert_eq!(resp.target_spec.driver, "go.compile");
        let out = match resp.target_spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        assert!(out.contains_key("a"));
    }

    #[tokio::test]
    async fn test_with_embed_build_lib_resolves_embed_in_driver() {
        require_go!();
        let sandbox = copy_fixture("with_embed");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("server", "build_lib"))
            .await
            .unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        // The compile reads the embeds from golist's package.bin.
        assert!(
            !deps.contains_key("embed"),
            "build_lib must not dep on a separate embed target"
        );
        assert!(
            deps.contains_key("golist"),
            "embedding build_lib must dep on golist for EmbedPatterns: {:?}",
            deps.keys().collect::<Vec<_>>()
        );
        let variant = match resp.target_spec.config.get("embed_variant").unwrap() {
            Value::List(v) => v,
            _ => panic!("embed_variant must be a list"),
        };
        assert_eq!(variant.len(), 1, "embedding package sets one embed_variant");
        assert!(matches!(&variant[0], Value::String(s) if s == "embed"));
    }

    #[tokio::test]
    async fn test_simple_lib_build_lib_no_embed() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("", "build_lib")).await.unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        assert!(!deps.contains_key("embed"));
        assert!(
            !deps.contains_key("golist"),
            "non-embed build_lib must not dep on golist"
        );
        let variant = match resp.target_spec.config.get("embed_variant").unwrap() {
            Value::List(v) => v,
            _ => panic!("embed_variant must be a list"),
        };
        assert!(variant.is_empty(), "non-embed package has no embed_variant");
    }

    #[tokio::test]
    async fn test_simple_lib_build_lib_default_deps_are_pluginfs_addrs() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("", "build_lib")).await.unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        let src_list = match deps.get("").unwrap() {
            Value::List(v) => v,
            _ => panic!("expected list"),
        };
        assert!(
            !src_list.is_empty(),
            "default dep group must not be empty for a package with go files"
        );
        for entry in src_list {
            let s = match entry {
                Value::String(s) => s,
                _ => panic!("expected string"),
            };
            assert!(
                s.contains("@heph/fs"),
                "each src dep must be a pluginfs addr, got: {}",
                s
            );
            assert!(
                s.ends_with(".go") || s.contains(".go"),
                "src dep must reference a .go file: {}",
                s
            );
        }
    }

    #[tokio::test]
    async fn test_list_simple_lib_no_go_src_target() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let names = provider_list(&p, "").await;
        assert!(
            !names.iter().any(|n| n == "_go_src"),
            "_go_src must not appear in list output: {:?}",
            names
        );
    }

    /// Hostbin's `@heph/bin` looks like a directory under the root go.mod that does
    /// not exist, and first-party decoding accepts such a one, for codegen. The Go
    /// provider must neither list nor resolve targets there. Otherwise its
    /// `build_lib` matches `label(go-build)`, and hostbin fails with "cannot find
    /// binary path".
    #[tokio::test]
    async fn test_other_providers_at_package_is_not_go() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let names = provider_list(&p, "@heph/bin").await;
        assert!(names.is_empty(), "@heph/bin must list nothing: {names:?}");
        let result = provider_get(&p, make_addr("@heph/bin", "build_lib")).await;
        assert!(matches!(result, Err(GetError::NotFound)));
    }

    // ---- non-Go package ----

    #[tokio::test]
    async fn test_non_go_package_returns_not_found() {
        require_go!();
        let sandbox = tempfile::tempdir().unwrap();
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let result = provider_get(&p, make_addr("somepkg", "build_lib")).await;
        assert!(matches!(result, Err(GetError::NotFound)));
    }

    // ---- list() tests ----

    async fn provider_list(p: &Provider, package: &str) -> Vec<String> {
        provider_list_with_states(p, package, vec![host_variant_state()]).await
    }

    /// `provider_list` with custom states. Both the request and the executor get
    /// them, as in `provider_get_with_states`.
    async fn provider_list_with_states(
        p: &Provider,
        package: &str,
        states: Vec<State>,
    ) -> Vec<String> {
        let ctoken = StdCancellationToken::new();
        let req = ListRequest {
            request_id: "test".to_string(),
            package: PkgBuf::from(package),
            states: states.clone(),
            executor: Arc::new(GoListTestExecutor {
                workspace_root: p.inner.workspace_root.clone(),
                source_map: HashMap::new(),
                states,
            }),
        };
        p.list(req, &ctoken)
            .await
            .unwrap()
            .map(|r| r.unwrap().addr.name.clone())
            .collect()
    }

    /// A library target must be listed for a variant that a **sibling** package
    /// declares, not only for those of its own package and its ancestors. Such a
    /// variant comes from `states_under`. An entry target is listed only for the
    /// variants of its package and its ancestors.
    #[tokio::test]
    async fn list_library_enumerates_sibling_variant_from_universe() {
        let sandbox = copy_fixture("simple_lib"); // a library package at the module root
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();

        // Only the package `other` declares `release`, so the root lib finds it
        // only through `states_under`.
        struct SiblingUniverse;
        impl ProviderExecutor for SiblingUniverse {
            fn result<'a>(
                &'a self,
                _addr: &'a Addr,
            ) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
                unimplemented!("list must not resolve results")
            }
            fn query<'a>(
                &'a self,
                _m: &'a hmodel::htmatcher::Matcher,
                _s: &'a [String],
            ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
                unimplemented!("list must not query")
            }
            fn states_under<'a>(
                &'a self,
                prefix: &'a PkgBuf,
            ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
                let release = Value::Map(HashMap::from([
                    ("goos".to_string(), Value::String("linux".into())),
                    ("goarch".to_string(), Value::String("amd64".into())),
                ]));
                let states = if prefix.as_str().is_empty() {
                    vec![State {
                        package: PkgBuf::from("other"),
                        provider: "go".to_string(),
                        state: HashMap::from([(
                            "variants".to_string(),
                            Value::Map(HashMap::from([("release".to_string(), release)])),
                        )]),
                    }]
                } else {
                    vec![]
                };
                Box::pin(async move { Ok(states) })
            }
        }

        let req = ListRequest {
            request_id: "test".to_string(),
            package: PkgBuf::from(""),
            states: vec![], // no ancestry variants for this package
            executor: Arc::new(SiblingUniverse),
        };
        let addrs: Vec<Addr> = p
            .list(req, &StdCancellationToken::new())
            .await
            .unwrap()
            .map(|r| r.unwrap().addr)
            .collect();

        // build_lib (library) lists the sibling's variant, pinned via `vp`.
        assert!(
            addrs.iter().any(|a| a.name == "build_lib"
                && a.args.get("v").map(String::as_str) == Some("release")
                && a.args.get("vp").map(String::as_str) == Some("other")),
            "sibling-declared variant must be listed on build_lib: {addrs:?}"
        );
        // build is an entry target, and neither the package nor an ancestor
        // declares a variant, so it is not listed.
        assert!(
            !addrs.iter().any(|a| a.name == "build"),
            "entry target must not list a variant absent from ancestry: {addrs:?}"
        );
    }

    /// `states_under` goes by path prefix, so it also returns a variant that a
    /// **nested module** (with its own `go.mod`) declares. The root module's
    /// `list` must NOT use it, because it belongs to another module.
    #[tokio::test]
    async fn list_library_excludes_nested_submodule_variant() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join("go.mod"),
            "module example.com/root\ngo 1.22\n",
        )
        .unwrap();
        std::fs::create_dir(ws.path().join("nested")).unwrap();
        std::fs::write(
            ws.path().join("nested/go.mod"),
            "module example.com/nested\ngo 1.22\n",
        )
        .unwrap();
        let p = Provider::new(ws.path().to_path_buf(), test_runtime()).unwrap();

        // The root module ("") and the nested one ("nested") both declare
        // `release`, and `states_under("")` returns both.
        struct NestedUniverse;
        impl ProviderExecutor for NestedUniverse {
            fn result<'a>(
                &'a self,
                _addr: &'a Addr,
            ) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
                unimplemented!("list must not resolve results")
            }
            fn query<'a>(
                &'a self,
                _m: &'a hmodel::htmatcher::Matcher,
                _s: &'a [String],
            ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
                unimplemented!("list must not query")
            }
            fn states_under<'a>(
                &'a self,
                prefix: &'a PkgBuf,
            ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
                let variant = || {
                    Value::Map(HashMap::from([
                        ("goos".to_string(), Value::String("linux".into())),
                        ("goarch".to_string(), Value::String("amd64".into())),
                    ]))
                };
                let go_state = |pkg: &str| State {
                    package: PkgBuf::from(pkg),
                    provider: "go".to_string(),
                    state: HashMap::from([(
                        "variants".to_string(),
                        Value::Map(HashMap::from([("release".to_string(), variant())])),
                    )]),
                };
                let states = if prefix.as_str().is_empty() {
                    vec![go_state(""), go_state("nested")]
                } else {
                    vec![]
                };
                Box::pin(async move { Ok(states) })
            }
        }

        let req = ListRequest {
            request_id: "test".to_string(),
            package: PkgBuf::from(""),
            states: vec![],
            executor: Arc::new(NestedUniverse),
        };
        let addrs: Vec<Addr> = p
            .list(req, &StdCancellationToken::new())
            .await
            .unwrap()
            .map(|r| r.unwrap().addr)
            .collect();

        // The root-module variant is listed (vp="").
        assert!(
            addrs
                .iter()
                .any(|a| a.name == "build_lib" && a.args.get("vp").map(String::as_str) == Some("")),
            "root-module variant must be listed: {addrs:?}"
        );
        // The nested module's variant must NOT be listed.
        assert!(
            !addrs
                .iter()
                .any(|a| a.args.get("vp").map(String::as_str) == Some("nested")),
            "nested submodule variant must not cross the module boundary: {addrs:?}"
        );
    }

    #[tokio::test]
    async fn test_list_with_test_includes_build_test() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let names = provider_list(&p, "pkg").await;
        assert!(
            names.iter().any(|n| n == "build_test"),
            "expected build_test in list: {:?}",
            names
        );
    }

    #[tokio::test]
    async fn test_list_with_test_includes_test() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let names = provider_list(&p, "pkg").await;
        assert!(
            names.iter().any(|n| n == "test"),
            "expected test in list: {:?}",
            names
        );
    }

    /// The race targets are listed, so a user finds them with `heph query`.
    #[tokio::test]
    async fn test_list_with_test_includes_race_targets() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let names = provider_list(&p, "pkg").await;
        for want in ["test_race", "xtest_race"] {
            assert!(
                names.iter().any(|n| n == want),
                "expected {want} in list: {names:?}"
            );
        }
    }

    // `list` gives every candidate target for any directory under a go.mod, and
    // `get` filters them with the `_golist` result. So for a package with no
    // `_test.go` files, `get` must give NotFound for build_test and test.
    #[tokio::test]
    async fn test_simple_lib_no_test_targets_via_get() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        assert!(matches!(
            provider_get(&p, make_addr("", "build_test")).await,
            Err(GetError::NotFound)
        ));
        assert!(matches!(
            provider_get(&p, make_addr("", "test")).await,
            Err(GetError::NotFound)
        ));
    }

    #[tokio::test]
    async fn test_list_with_test_includes_build_lib() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let names = provider_list(&p, "pkg").await;
        assert!(
            names.iter().any(|n| n == "build_lib"),
            "expected build_lib in list: {:?}",
            names
        );
    }

    #[tokio::test]
    async fn test_list_test_only_pkg_includes_build_test() {
        require_go!();
        let sandbox = copy_fixture("test_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let names = provider_list(&p, "pkg").await;
        assert!(
            names.iter().any(|n| n == "build_test"),
            "expected build_test in list for test-only package: {:?}",
            names
        );
    }

    #[tokio::test]
    async fn test_list_test_only_pkg_includes_test() {
        require_go!();
        let sandbox = copy_fixture("test_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let names = provider_list(&p, "pkg").await;
        assert!(
            names.iter().any(|n| n == "test"),
            "expected test in list for test-only package: {:?}",
            names
        );
    }

    // A package with only external test files (`package pkg_test`) has no
    // GoFiles, so its `build_lib` must resolve to NotFound.
    #[tokio::test]
    async fn test_test_only_pkg_build_lib_not_found_via_get() {
        require_go!();
        let sandbox = copy_fixture("test_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        assert!(matches!(
            provider_get(&p, make_addr("pkg", "build_lib")).await,
            Err(GetError::NotFound)
        ));
    }

    // The test_only fixture has ONLY external test files (package pkg_test).
    // `build_test` and `test` are for internal tests, so they are NotFound, and
    // the xtest targets exist.
    #[tokio::test]
    async fn test_test_only_build_xtest_exists() {
        require_go!();
        let sandbox = copy_fixture("test_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "build_xtest"))
            .await
            .unwrap();
        assert_eq!(resp.target_spec.driver, "go.link");
        let out = match resp.target_spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        assert!(out.contains_key("bin"));
    }

    #[tokio::test]
    async fn test_test_only_xtest_exists() {
        require_go!();
        let sandbox = copy_fixture("test_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let _resp = provider_get(&p, make_addr("pkg", "xtest")).await.unwrap();
    }

    #[tokio::test]
    async fn test_test_only_internal_build_test_not_found() {
        require_go!();
        let sandbox = copy_fixture("test_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let result = provider_get(&p, make_addr("pkg", "build_test")).await;
        assert!(matches!(result, Err(GetError::NotFound)));
    }

    // A package with only external tests has no GoFiles, and so no `build_lib`.
    // Its `build_xtest` must have no importcfg entry for P, or it would depend on
    // a target that does not exist.
    #[tokio::test]
    async fn xtest_only_build_xtest_omits_p_slot() {
        require_go!();
        let sandbox = copy_fixture("test_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "build_xtest"))
            .await
            .unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        let p_group =
            crate::plugingo::addr_util::import_path_to_dep_group("example.com/testonly/pkg");
        assert!(
            !deps.contains_key(&p_group),
            "xtest-only bin must not reference build_lib for P: {:?}",
            deps.keys().collect::<Vec<_>>()
        );
        let ips = link_import_paths(&resp.target_spec).await;
        assert!(
            !ips.contains(&"example.com/testonly/pkg".to_string()),
            "no importcfg entry for P: {ips:?}"
        );
        assert!(
            ips.contains(&"example.com/testonly/pkg_test".to_string()),
            "P_test is: {ips:?}"
        );
    }

    // ---- test_only_internal ----
    // The package has only internal test files (`package pkg`): TestGoFiles but no
    // GoFiles. build_lib, build_xtest and build_xtest_lib must be NotFound, and
    // build_test, test and build_test_lib must resolve.

    #[tokio::test]
    async fn test_only_internal_build_lib_not_found() {
        require_go!();
        let sandbox = copy_fixture("test_only_internal");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        assert!(matches!(
            provider_get(&p, make_addr("pkg", "build_lib")).await,
            Err(GetError::NotFound)
        ));
    }

    #[tokio::test]
    async fn test_only_internal_build_test_lib_exists() {
        require_go!();
        let sandbox = copy_fixture("test_only_internal");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "build_test_lib"))
            .await
            .unwrap();
        assert_eq!(resp.target_spec.driver, "go.compile");
    }

    #[tokio::test]
    async fn test_only_internal_build_test_exists() {
        require_go!();
        let sandbox = copy_fixture("test_only_internal");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "build_test"))
            .await
            .unwrap();
        let out = match resp.target_spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        assert!(out.contains_key("bin"));
    }

    #[tokio::test]
    async fn test_only_internal_test_exists() {
        require_go!();
        let sandbox = copy_fixture("test_only_internal");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let _ = provider_get(&p, make_addr("pkg", "test")).await.unwrap();
    }

    #[tokio::test]
    async fn test_only_internal_xtest_variants_not_found() {
        require_go!();
        let sandbox = copy_fixture("test_only_internal");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        for name in [
            "build_xtest",
            "build_xtest_lib",
            "build_xtestmain_lib",
            "xtest",
            "xtestmain",
        ] {
            assert!(
                matches!(
                    provider_get(&p, make_addr("pkg", name)).await,
                    Err(GetError::NotFound)
                ),
                "{name} must be NotFound for test-only-internal package"
            );
        }
    }

    // ---- test_xtest_only ----
    // The package has internal (`package pkg`) and external (`package pkg_test`)
    // test files, but no GoFiles. The external tests import P, so they must use
    // its build_test_lib: it has no build_lib.

    #[tokio::test]
    async fn test_xtest_only_build_lib_not_found() {
        require_go!();
        let sandbox = copy_fixture("test_xtest_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        assert!(matches!(
            provider_get(&p, make_addr("pkg", "build_lib")).await,
            Err(GetError::NotFound)
        ));
    }

    #[tokio::test]
    async fn test_xtest_only_build_test_exists() {
        require_go!();
        let sandbox = copy_fixture("test_xtest_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let _ = provider_get(&p, make_addr("pkg", "build_test"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_xtest_only_build_xtest_exists() {
        require_go!();
        let sandbox = copy_fixture("test_xtest_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let _ = provider_get(&p, make_addr("pkg", "build_xtest"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_xtest_only_build_xtest_p_slot_uses_test_lib() {
        require_go!();
        let sandbox = copy_fixture("test_xtest_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "build_xtest"))
            .await
            .unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        let p_group =
            crate::plugingo::addr_util::import_path_to_dep_group("example.com/testxtestonly/pkg");
        let entry = deps
            .get(&p_group)
            .expect("xtest bin must include P's lib group");
        let s = match entry {
            Value::List(v) => match &v[0] {
                Value::String(s) => s.clone(),
                _ => panic!(),
            },
            _ => panic!(),
        };
        assert!(
            s.contains("build_test_lib"),
            "P in xtest bin must reference build_test_lib for test+xtest-only pkg: {s}"
        );
        assert!(
            !s.contains(":build_lib"),
            "P must NOT reference normal build_lib: {s}"
        );
        assert!(
            link_import_paths(&resp.target_spec)
                .await
                .contains(&"example.com/testxtestonly/pkg".to_string()),
            "P is an importcfg entry of the xtest bin"
        );
    }

    #[tokio::test]
    async fn test_xtest_only_build_xtest_lib_p_in_importcfg_uses_test_lib() {
        require_go!();
        let sandbox = copy_fixture("test_xtest_only");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("pkg", "build_xtest_lib"))
            .await
            .unwrap();
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        let p_group =
            crate::plugingo::addr_util::import_path_to_dep_group("example.com/testxtestonly/pkg");
        let entry = deps
            .get(&p_group)
            .expect("xtest_lib must include P in importcfg (xtest source imports P)");
        let s = match entry {
            Value::List(v) => match &v[0] {
                Value::String(s) => s.clone(),
                _ => panic!(),
            },
            _ => panic!(),
        };
        assert!(
            s.contains("build_test_lib"),
            "P in xtest_lib must reference build_test_lib for test+xtest-only pkg: {s}"
        );
    }

    // ---- mod-asm ----

    #[tokio::test]
    async fn test_mod_asm_build_lib_driver() {
        require_go!();
        let sandbox = copy_fixture("mod-asm");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resp = provider_get(&p, make_addr("", "build_lib")).await.unwrap();
        assert_eq!(resp.target_spec.driver, "go.compile");
    }

    #[tokio::test]
    async fn test_mod_asm_thirdparty_with_sfiles_generates_asm_steps() {
        require_go!();
        let sandbox = copy_fixture("mod-asm");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();

        // github.com/klauspost/cpuid/v2 has assembly on all architectures
        let addr = make_addr(
            "@heph/go/thirdparty/github.com/klauspost/cpuid/v2@v2.2.5",
            "build_lib",
        );
        let resp = match provider_get(&p, addr).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("skipping: could not get cpuid build_lib: {:?}", e);
                return;
            }
        };

        let cfg = &resp.target_spec.config;
        let s_files = match cfg.get("s_files").unwrap() {
            Value::List(v) => v,
            _ => panic!("s_files must be a list"),
        };
        // Check the asm deps only when the package has .s files on this platform.
        // The `go.compile` driver derives the asm, symabis and pack steps from
        // `s_files` when it runs.
        if !s_files.is_empty() {
            let deps = match cfg.get("deps").unwrap() {
                Value::Map(m) => m,
                _ => panic!("deps must be a map"),
            };
            assert!(
                deps.contains_key("asm"),
                "asm package must stage its .s sources in the `asm` dep group: {:?}",
                deps.keys().collect::<Vec<_>>()
            );
        }
    }

    fn state_with_root(pkg: &str, root: bool) -> State {
        let mut m = HashMap::new();
        m.insert("go_codegen_root".to_string(), Value::Bool(root));
        State {
            package: PkgBuf::from(pkg),
            provider: "go".to_string(),
            state: m,
        }
    }

    #[test]
    fn pick_codegen_root_picks_deepest_matching_state() {
        let states = vec![
            state_with_root("src", true),
            state_with_root("src/foo", true),
            state_with_root("other", true),
        ];
        let picked = pick_codegen_root(&states).unwrap();
        assert_eq!(picked.package.as_str(), "src/foo");
    }

    #[test]
    fn pick_codegen_root_ignores_states_with_root_false() {
        let states = vec![state_with_root("src", false)];
        let picked = pick_codegen_root(&states);
        assert!(picked.is_none());
    }

    #[test]
    fn pick_codegen_root_returns_none_when_no_states() {
        let picked = pick_codegen_root(&[]);
        assert!(picked.is_none());
    }

    #[test]
    fn pick_codegen_root_matches_root_state_at_empty_pkg() {
        let states = vec![state_with_root("", true)];
        let picked = pick_codegen_root(&states).unwrap();
        assert_eq!(picked.package.as_str(), "");
    }

    /// `skip = true` → `test = False` (disabled); `skip = false` → `test = True`.
    fn state_with_test_skip(pkg: &str, skip: bool) -> State {
        let mut m = HashMap::new();
        m.insert("test".to_string(), Value::Bool(!skip));
        State {
            package: PkgBuf::from(pkg),
            provider: "go".to_string(),
            state: m,
        }
    }

    #[test]
    fn pick_test_skip_false_when_no_states() {
        assert!(!pick_test_skip(&[], "foo"));
    }

    #[test]
    fn pick_test_skip_true_when_state_sets_skip_for_own_package() {
        let states = vec![state_with_test_skip("", true)];
        assert!(pick_test_skip(&states, ""));
    }

    #[test]
    fn pick_test_skip_non_recursive_does_not_reach_descendants() {
        // `test = False` at `foo` only disables `foo`'s own tests; `foo/bar` runs.
        let states = vec![state_with_test_skip("foo", true)];
        assert!(pick_test_skip(&states, "foo"));
        assert!(!pick_test_skip(&states, "foo/bar"));
    }

    #[test]
    fn pick_test_skip_recursive_reaches_descendants() {
        let states = vec![with_recursive(state_with_test_skip("foo", true))];
        assert!(pick_test_skip(&states, "foo/bar"));
    }

    #[test]
    fn pick_test_skip_deeper_state_overrides_recursive_ancestor() {
        // Recursive root says test=False (skip); deeper pkg says test=True → run.
        let states = vec![
            with_recursive(state_with_test_skip("", true)),
            state_with_test_skip("src/foo", false),
        ];
        assert!(!pick_test_skip(&states, "src/foo"));
    }

    #[test]
    fn pick_test_skip_struct_form_leaves_tests_enabled() {
        // A deeper `test = {env: ...}` enables tests again under a recursive root
        // that disables them: a struct means that the tests run.
        let states = vec![
            with_recursive(state_with_test_skip("", true)),
            state_with_test_map(
                "src/foo",
                vec![(
                    "env",
                    Value::Map(HashMap::from([(
                        "FOO".to_string(),
                        Value::String("1".to_string()),
                    )])),
                )],
            ),
        ];
        assert!(!pick_test_skip(&states, "src/foo"));
    }

    #[test]
    fn pick_test_skip_state_without_test_key_returns_false() {
        let mut m = HashMap::new();
        m.insert("other".to_string(), Value::Bool(true));
        let states = vec![State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: m,
        }];
        assert!(!pick_test_skip(&states, ""));
    }

    /// `skip = true` -> `lint = False` (disabled); `skip = false` -> `lint = True`.
    fn state_with_lint_skip(pkg: &str, skip: bool) -> State {
        let mut m = HashMap::new();
        m.insert("lint".to_string(), Value::Bool(!skip));
        State {
            package: PkgBuf::from(pkg),
            provider: "go".to_string(),
            state: m,
        }
    }

    #[test]
    fn pick_lint_skip_false_when_no_states() {
        assert!(!pick_lint_skip(&[], "foo"));
    }

    #[test]
    fn pick_lint_skip_true_when_state_sets_skip_for_own_package() {
        let states = vec![state_with_lint_skip("foo", true)];
        assert!(pick_lint_skip(&states, "foo"));
    }

    #[test]
    fn pick_lint_skip_non_recursive_does_not_reach_descendants() {
        let states = vec![state_with_lint_skip("foo", true)];
        assert!(pick_lint_skip(&states, "foo"));
        assert!(!pick_lint_skip(&states, "foo/bar"));
    }

    #[test]
    fn pick_lint_skip_recursive_reaches_descendants() {
        let states = vec![with_recursive(state_with_lint_skip("foo", true))];
        assert!(pick_lint_skip(&states, "foo/bar"));
    }

    #[test]
    fn pick_lint_skip_deeper_state_overrides_recursive_ancestor() {
        let states = vec![
            with_recursive(state_with_lint_skip("", true)),
            state_with_lint_skip("src/foo", false),
        ];
        assert!(!pick_lint_skip(&states, "src/foo"));
    }

    #[test]
    fn lint_and_test_toggles_are_independent() {
        let states = vec![state_with_test_skip("foo", true)];
        assert!(pick_test_skip(&states, "foo"));
        assert!(!pick_lint_skip(&states, "foo"));

        let states = vec![state_with_lint_skip("foo", true)];
        assert!(pick_lint_skip(&states, "foo"));
        assert!(!pick_test_skip(&states, "foo"));
    }

    fn test_env_is_empty(env: &target_test::TestEnv) -> bool {
        env.env.is_empty()
            && env.runtime_env.is_empty()
            && env.pass_env.is_empty()
            && env.runtime_pass_env.is_empty()
            && env.pre_run.is_empty()
    }

    fn state_with_test_map(pkg: &str, entries: Vec<(&str, Value)>) -> State {
        let test_map: HashMap<String, Value> = entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        let mut m = HashMap::new();
        m.insert("test".to_string(), Value::Map(test_map));
        State {
            package: PkgBuf::from(pkg),
            provider: "go".to_string(),
            state: m,
        }
    }

    #[test]
    fn pick_test_env_empty_when_no_states() {
        let env = pick_test_env(&[], "foo").unwrap();
        assert!(test_env_is_empty(&env));
    }

    #[test]
    fn pick_test_env_reads_all_four_knobs() {
        let states = vec![state_with_test_map(
            "foo",
            vec![
                (
                    "env",
                    Value::Map(HashMap::from([(
                        "FOO".to_string(),
                        Value::String("1".to_string()),
                    )])),
                ),
                (
                    "runtime_env",
                    Value::Map(HashMap::from([(
                        "BAR".to_string(),
                        Value::String("2".to_string()),
                    )])),
                ),
                (
                    "pass_env",
                    Value::List(vec![Value::String("HOME".to_string())]),
                ),
                (
                    "runtime_pass_env",
                    Value::List(vec![Value::String("PATH".to_string())]),
                ),
            ],
        )];
        let env = pick_test_env(&states, "foo").unwrap();
        assert_eq!(env.env.get("FOO").map(String::as_str), Some("1"));
        assert_eq!(env.runtime_env.get("BAR").map(String::as_str), Some("2"));
        assert_eq!(env.pass_env, vec!["HOME".to_string()]);
        assert_eq!(env.runtime_pass_env, vec!["PATH".to_string()]);
    }

    #[test]
    fn pick_test_env_applies_only_to_exact_package_not_ancestors() {
        // The state of the ancestor `foo` must NOT reach `foo/bar`'s test targets.
        let states = vec![state_with_test_map(
            "foo",
            vec![(
                "env",
                Value::Map(HashMap::from([(
                    "FOO".to_string(),
                    Value::String("1".to_string()),
                )])),
            )],
        )];
        let env = pick_test_env(&states, "foo/bar").unwrap();
        assert!(test_env_is_empty(&env));
    }

    #[test]
    fn pick_test_env_errors_on_non_string_env_value() {
        let states = vec![state_with_test_map(
            "foo",
            vec![(
                "env",
                Value::Map(HashMap::from([("FOO".to_string(), Value::Int(3))])),
            )],
        )];
        assert!(pick_test_env(&states, "foo").is_err());
    }

    /// A `test` state that `get` rejects is never an error of `list`. `list` gives
    /// the test driver as unknown instead, so the engine reads the spec to know
    /// it. For a good state, `list` gives `bash` with a `pre_run` and `exec`
    /// without one.
    #[test]
    fn pick_test_env_failure_leaves_driver_unknown() {
        let kind = GoPackageKind::FirstParty {
            module_root: PathBuf::from("m"),
            module_path: "example.com/m".to_string(),
            import_path: "example.com/m/foo".to_string(),
            src_dir: PathBuf::from("m/foo"),
        };
        let bad = vec![state_with_test_map(
            "foo",
            vec![("skip", Value::Bool(true))],
        )];
        let cx = list_context(&kind, &bad, "foo", false);
        assert_eq!(cx.test_driver, None);
        assert!(
            !cx.entrypoint_families,
            "a chain get rejects lists no family"
        );
        assert_eq!(listed::facts("test", false, cx).driver(), None);
        // The labels are still known: only the driver depends on the state.
        assert_eq!(
            listed::facts("test", false, cx).labels(),
            Some(&["go-test".to_string(), "test".to_string()][..])
        );

        let pre_run = vec![state_with_test_map(
            "foo",
            vec![(
                "pre_run",
                Value::List(vec![Value::String("echo hi".to_string())]),
            )],
        )];
        assert_eq!(
            list_context(&kind, &pre_run, "foo", false).test_driver,
            Some("bash")
        );
        assert!(list_context(&kind, &pre_run, "foo", false).entrypoint_families);
        assert_eq!(
            list_context(&kind, &[], "foo", false).test_driver,
            Some("exec")
        );
    }

    /// A package whose tests have a runner, from a `provider_state` or from the
    /// plugin, lists no entrypoint family, because an entrypoint refuses
    /// `runner`.
    #[test]
    fn a_test_runner_lists_no_ide_entrypoints() {
        let kind = GoPackageKind::FirstParty {
            module_root: PathBuf::from("m"),
            module_path: "example.com/m".to_string(),
            import_path: "example.com/m/foo".to_string(),
            src_dir: PathBuf::from("m/foo"),
        };
        let runner = vec![state_with_test_map(
            "foo",
            vec![("runner", Value::String("//tools:env".to_string()))],
        )];
        assert!(!list_context(&kind, &runner, "foo", false).entrypoint_families);
        assert!(!list_context(&kind, &[], "foo", true).entrypoint_families);
        assert!(list_context(&kind, &[], "foo", false).entrypoint_families);
    }

    #[test]
    fn pick_test_env_errors_on_unknown_key() {
        // `test = {"skip": True}` is a mistake: `test = False` disables tests, not
        // a `skip` key. It must be an error, not be ignored.
        let states = vec![state_with_test_map(
            "foo",
            vec![("skip", Value::Bool(true))],
        )];
        let err = pick_test_env(&states, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("skip"), "error must name the bad key: {msg}");
        assert!(
            msg.contains("test = False"),
            "error must point to the correct disable syntax: {msg}"
        );
    }

    #[test]
    fn pick_test_env_reads_pre_run_lines_in_order() {
        let states = vec![state_with_test_map(
            "foo",
            vec![(
                "pre_run",
                Value::List(vec![
                    Value::String("a".to_string()),
                    Value::String("b".to_string()),
                    Value::String("c".to_string()),
                ]),
            )],
        )];
        let env = pick_test_env(&states, "foo").unwrap();
        assert_eq!(env.pre_run, vec!["a", "b", "c"]);
    }

    /// With `test = {"runner": ...}`, a package runs its tests somewhere other than
    /// directly on the host, e.g. in a devenv shell or a container.
    #[test]
    fn pick_test_env_reads_the_runner() {
        let states = vec![state_with_test_map(
            "foo",
            vec![("runner", Value::String("//tools/devenv:runner".to_string()))],
        )];
        let env = pick_test_env(&states, "foo").unwrap();
        assert_eq!(env.runner.as_deref(), Some("//tools/devenv:runner"));
    }

    /// An empty runner means no runner, as an absent one does. An empty string is
    /// not an address, so on a spec it would fail the target.
    #[test]
    fn pick_test_env_runner_is_absent_by_default_and_when_empty() {
        let none = pick_test_env(&[], "foo").unwrap();
        assert_eq!(none.runner, None);

        let empty = vec![state_with_test_map(
            "foo",
            vec![("runner", Value::String(String::new()))],
        )];
        assert_eq!(pick_test_env(&empty, "foo").unwrap().runner, None);
    }

    /// An unknown key in the `test = {...}` map must be an error that names it.
    /// Otherwise the tests of a package with a misspelled `runner` would silently
    /// run on the host.
    #[test]
    fn pick_test_env_rejects_an_unknown_key() {
        let states = vec![state_with_test_map(
            "foo",
            vec![("runnr", Value::String("//x:y".to_string()))],
        )];
        let err = pick_test_env(&states, "foo").expect_err("typo must be rejected");
        assert!(format!("{err:#}").contains("runnr"), "{err:#}");
        assert!(
            format!("{err:#}").contains("the go provider_state of //foo"),
            "{err:#}"
        );
    }

    /// An empty or null `runner` is not set, so an ancestor's still applies; a
    /// value that is no string is refused, not dropped.
    #[test]
    fn pick_test_env_runner_that_is_not_set_keeps_the_ancestors() {
        let with = |runner: Value| {
            let states = [
                with_recursive(state_with_test_map(
                    "foo",
                    vec![("runner", Value::String("//tools:env".to_string()))],
                )),
                state_with_test_map("foo/bar", vec![("runner", runner)]),
            ];
            pick_test_env(&states, "foo/bar").map(|env| env.runner)
        };
        for unset in [Value::Null(), Value::String(String::new())] {
            assert_eq!(with(unset).unwrap().as_deref(), Some("//tools:env"));
        }
        for wrong in [
            Value::Int(1),
            Value::List(vec![]),
            Value::Map(HashMap::new()),
        ] {
            let err = format!("{:#}", with(wrong).unwrap_err());
            assert!(err.contains("//foo/bar: parse `runner`"), "{err}");
            assert!(!err.contains("test = False"), "{err}");
        }
    }

    /// The run target's driver resolves references in these fields, so they
    /// reach it as written. It refuses them in the others.
    #[test]
    fn pick_test_env_keeps_references_as_written() {
        let r = "${read://pkg:v}";
        let text = || Value::String(r.to_string());
        let map = || Value::Map(HashMap::from([("V".to_string(), text())]));
        let states = [state_with_test_map(
            "foo",
            vec![
                ("env", map()),
                ("runtime_env", map()),
                ("pre_run", Value::List(vec![text()])),
            ],
        )];
        let env = pick_test_env(&states, "foo").unwrap();
        let expected = BTreeMap::from([("V".to_string(), r.to_string())]);
        assert_eq!(env.env, expected);
        assert_eq!(env.runtime_env, expected);
        assert_eq!(env.pre_run, [r]);
        for key in ["pass_env", "runtime_pass_env", "runner"] {
            let states = [state_with_test_map("foo", vec![(key, text())])];
            let err = format!("{:#}", pick_test_env(&states, "foo").unwrap_err());
            assert!(err.contains("deferred value reference"), "{key}: {err}");
        }
    }

    /// `test_gen` reports a mistake in `gen`; `test` still runs.
    #[test]
    fn pick_test_env_does_not_read_gen() {
        for wrong in [
            Value::Int(1),
            Value::Map(HashMap::from([("outs".to_string(), Value::Int(1))])),
        ] {
            let states = [state_with_test_map(
                "foo",
                vec![("gen", wrong), env_entry("A", "1")],
            )];
            let env = pick_test_env(&states, "foo").expect("`gen` is not read");
            assert_eq!(env.env["A"], "1");
        }
    }

    /// A null `resources` declares nothing, over an ancestor's too.
    #[test]
    fn pick_test_env_null_resources_replace_the_ancestors() {
        let states = [
            state_with_test_resources("foo", true, vec![("cpu", Value::Int(4))]),
            state_with_test_map("foo/bar", vec![("resources", Value::Null())]),
        ];
        let env = pick_test_env(&states, "foo/bar").unwrap();
        assert_eq!(env.resources, Some(Value::Null()));
        check_test_resources(&env, &make_addr("foo/bar", "test")).expect("null is accepted");
    }

    /// A go `provider_state` carrying `test.resources`, recursive or not.
    fn state_with_test_resources(
        pkg: &str,
        recursive: bool,
        resources: Vec<(&str, Value)>,
    ) -> State {
        let mut s = state_with_test_map(
            pkg,
            vec![(
                "resources",
                Value::Map(
                    resources
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                ),
            )],
        );
        if recursive {
            s.state.insert("recursive".to_string(), Value::Bool(true));
        }
        s
    }

    /// The spec's resources after exec's own `parse` moved them onto the def.
    async fn def_resources(spec: hplugin::provider::TargetSpec) -> hplugin::driver::Resources {
        use hdriver_support::driver_managed::ManagedDriver as _;
        use hplugin::driver::ParseRequest;
        hplugin_exec::pluginexec::Driver::new_exec()
            .parse(
                ParseRequest {
                    request_id: "test".to_string(),
                    target_spec: Arc::new(spec),
                },
                &StdCancellationToken::new(),
            )
            .await
            .expect("exec parses the run target")
            .target_def
            .resources
    }

    /// A recursive `test.resources` reaches the defs of a descendant's run targets:
    /// `test`, and `test_race`, the same target built with the race detector. The
    /// build of the test binary keeps the default. A deeper state overrides one
    /// pool and keeps the rest. A bad amount fails at `get`, and the error names
    /// the run target.
    #[tokio::test]
    async fn go_test_state_resources_reach_the_run_targets() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let root_only = vec![
            host_variant_state(),
            state_with_test_resources(
                "",
                true,
                vec![
                    ("cpu", Value::Int(4)),
                    ("memory", Value::String("1G".into())),
                ],
            ),
        ];
        for name in ["test", "test_race"] {
            let spec = provider_get_with_states(&p, make_addr("pkg", name), root_only.clone())
                .await
                .unwrap()
                .target_spec;
            assert_eq!(spec.driver, "exec", "{name}");
            let r = def_resources(spec).await;
            assert_eq!(r.declared("cpu"), Some("4"), "{name}");
            assert_eq!(r.declared("memory"), Some("1G"), "{name}");
        }
        let build_test =
            provider_get_with_states(&p, make_addr("pkg", "build_test"), root_only.clone())
                .await
                .unwrap()
                .target_spec;
        assert!(
            !build_test.config.contains_key("resources"),
            "build_test keeps the default cost: {:?}",
            build_test.config.get("resources")
        );

        // The package's own state overrides `memory`; `cpu` comes from the root.
        let mut deeper = root_only.clone();
        deeper.push(state_with_test_resources(
            "pkg",
            false,
            vec![("memory", Value::String("2G".into()))],
        ));
        let spec = provider_get_with_states(&p, make_addr("pkg", "test"), deeper)
            .await
            .unwrap()
            .target_spec;
        let r = def_resources(spec).await;
        assert_eq!(r.declared("cpu"), Some("4"));
        assert_eq!(r.declared("memory"), Some("2G"));

        let bad = vec![
            host_variant_state(),
            state_with_test_resources("pkg", false, vec![("cpu", Value::Int(-1))]),
        ];
        let err = match provider_get_with_states(&p, make_addr("pkg", "test"), bad).await {
            Ok(r) => panic!("cpu -1 must fail, got {:?}", r.target_spec.config),
            Err(GetError::Other(e)) => format!("{e:#}"),
            Err(e) => panic!("expected a parse error, got {e:?}"),
        };
        assert!(err.contains("//pkg:test"), "names the run target: {err}");
        assert!(err.contains("resources.cpu"), "names the pool: {err}");
    }

    /// heph sets neither `GOMAXPROCS` nor `GOMEMLIMIT` on anything the Go provider
    /// generates. A Go process sizes itself from the host, and resources reach no
    /// Go def hash. The test covers every spec a test package resolves to, and the
    /// env of the in-process Go drivers, which comes from `go_tool_env`.
    #[tokio::test]
    async fn go_targets_set_no_gomaxprocs_or_gomemlimit() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let resources = vec![
            host_variant_state(),
            state_with_test_resources(
                "",
                true,
                vec![
                    ("cpu", Value::Int(4)),
                    ("memory", Value::String("1G".into())),
                ],
            ),
        ];
        let mut seen = 0;
        for name in [
            "build_lib",
            "build_test_lib",
            "build_testmain_lib",
            "build_test",
            "test",
            "test_race",
            "_golist",
        ] {
            let Ok(resp) =
                provider_get_with_states(&p, make_addr("pkg", name), resources.clone()).await
            else {
                continue;
            };
            seen += 1;
            let text = format!("{:?}", resp.target_spec.config);
            for knob in ["GOMAXPROCS", "GOMEMLIMIT"] {
                assert!(!text.contains(knob), "{name} carries {knob}: {text}");
            }
        }
        assert!(seen >= 4, "most of the package's targets resolved ({seen})");
        for race in [false, true] {
            let env = format!(
                "{:?}",
                crate::plugingo::toolchain::go_tool_env(
                    "linux",
                    "amd64",
                    race,
                    &[],
                    std::path::Path::new("goroot"),
                    std::path::Path::new("gocache"),
                )
            );
            for knob in ["GOMAXPROCS", "GOMEMLIMIT"] {
                assert!(
                    !env.contains(knob),
                    "the Go build env carries {knob}: {env}"
                );
            }
        }
    }

    #[test]
    fn pick_test_env_pre_run_applies_only_to_exact_package() {
        // The pre_run of the ancestor `foo` must NOT reach `foo/bar`'s test
        // targets.
        let states = vec![state_with_test_map(
            "foo",
            vec![(
                "pre_run",
                Value::List(vec![Value::String("setup".to_string())]),
            )],
        )];
        let env = pick_test_env(&states, "foo/bar").unwrap();
        assert!(env.pre_run.is_empty());
    }

    #[test]
    fn pick_test_env_errors_on_non_string_pre_run_item() {
        let states = vec![state_with_test_map(
            "foo",
            vec![(
                "pre_run",
                Value::List(vec![Value::String("ok".to_string()), Value::Bool(true)]),
            )],
        )];
        assert!(pick_test_env(&states, "foo").is_err());
    }

    /// Add `recursive = True` to an existing State.
    fn with_recursive(mut s: State) -> State {
        s.state.insert("recursive".to_string(), Value::Bool(true));
        s
    }

    /// A `test` struct `env` knob carrying a single `key=val` pair.
    fn env_entry(key: &str, val: &str) -> (&'static str, Value) {
        (
            "env",
            Value::Map(HashMap::from([(
                key.to_string(),
                Value::String(val.to_string()),
            )])),
        )
    }

    fn state_with_link_map(pkg: &str, entries: Vec<(&str, Value)>) -> State {
        let link_map: HashMap<String, Value> = entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        let mut m = HashMap::new();
        m.insert("link".to_string(), Value::Map(link_map));
        State {
            package: PkgBuf::from(pkg),
            provider: "go".to_string(),
            state: m,
        }
    }

    #[test]
    fn pick_test_env_recursive_applies_to_descendants() {
        // `recursive = True` at ancestor `foo` reaches `foo/bar`'s test target.
        let states = vec![with_recursive(state_with_test_map(
            "foo",
            vec![env_entry("FOO", "1")],
        ))];
        let env = pick_test_env(&states, "foo/bar").unwrap();
        assert_eq!(env.env.get("FOO").map(String::as_str), Some("1"));
    }

    #[test]
    fn pick_test_env_deeper_package_overrides_recursive_ancestor() {
        // Recursive ancestor sets FOO=1; the exact package overrides FOO=2.
        let states = vec![
            with_recursive(state_with_test_map("foo", vec![env_entry("FOO", "1")])),
            state_with_test_map("foo/bar", vec![env_entry("FOO", "2")]),
        ];
        let env = pick_test_env(&states, "foo/bar").unwrap();
        assert_eq!(env.env.get("FOO").map(String::as_str), Some("2"));
    }

    #[test]
    fn pick_link_empty_when_no_states() {
        let link = pick_link(&[], "foo").unwrap();
        assert!(link.flags.is_empty() && link.deps.is_empty());
    }

    #[test]
    fn pick_link_reads_all_knobs() {
        let states = vec![state_with_link_map(
            "foo",
            vec![
                ("flags", Value::List(vec![Value::String("-s".to_string())])),
                (
                    "deps",
                    Value::List(vec![Value::String("//a:b".to_string())]),
                ),
            ],
        )];
        let link = pick_link(&states, "foo").unwrap();
        assert_eq!(link.flags, vec!["-s".to_string()]);
        // A plain list lands in the default (empty) group.
        assert_eq!(
            link.deps,
            BTreeMap::from([(String::new(), vec!["//a:b".to_string()])])
        );
    }

    #[test]
    fn pick_link_deps_accept_named_group_map() {
        let states = vec![state_with_link_map(
            "foo",
            vec![(
                "deps",
                Value::Map(HashMap::from([
                    (
                        "assets".to_string(),
                        Value::List(vec![Value::String("//a:b".to_string())]),
                    ),
                    ("data".to_string(), Value::String("//c:d".to_string())),
                ])),
            )],
        )];
        let link = pick_link(&states, "foo").unwrap();
        // A bare string value in a map entry is coerced to a single-element list.
        assert_eq!(
            link.deps,
            BTreeMap::from([
                ("assets".to_string(), vec!["//a:b".to_string()]),
                ("data".to_string(), vec!["//c:d".to_string()]),
            ])
        );
    }

    /// `runtime_deps` puts nothing beside the binary, so it is refused, in either
    /// shape and even when empty. The error is not the one for an unknown key: it
    /// says what to write instead, `${runtime_read://…}` in a flag.
    #[test]
    fn link_runtime_deps_is_refused_with_the_rewrite() {
        for value in [
            Value::List(vec![Value::String("//c:d".to_string())]),
            Value::Map(HashMap::from([(
                "data".to_string(),
                Value::String("//c:d".to_string()),
            )])),
            Value::List(vec![]),
            Value::Null(),
        ] {
            let states = vec![state_with_link_map("foo", vec![("runtime_deps", value)])];
            let err = format!("{:#}", pick_link(&states, "foo").unwrap_err());
            assert!(err.contains("link.runtime_deps"), "names the key: {err}");
            assert!(
                err.contains(r#"flags = ["-X", "main.version=${runtime_read://pkg:version}"]"#),
                "gives the rewrite: {err}"
            );
            assert!(!err.contains("unknown option"), "{err}");
        }
    }

    /// Link flags are argv: shell syntax, deferred references and embedded
    /// spaces are kept exactly as written, one entry per argument.
    #[test]
    fn link_flags_pass_through_as_written() {
        let flags = |fs: &[&str]| {
            vec![state_with_link_map(
                "foo",
                vec![(
                    "flags",
                    Value::List(fs.iter().map(|f| Value::String((*f).to_string())).collect()),
                )],
            )]
        };
        let ok = [
            "main.v=$VERSION",
            "main.v=${VAR}",
            "main.v=$(cat VERSION)",
            "main.v=`cat VERSION`",
            "main.v=${read://pkg:version}",
            "main.v=${runtime_read://pkg:version}",
            "-extldflags=-static -pie",
        ];
        let link = pick_link(&flags(&ok), "foo").expect("accepted");
        assert_eq!(link.flags, ok);
    }

    /// A group in a user's `link.deps` must not have the name of one of the
    /// plugin's own groups, or a name for which the exec driver makes the same
    /// variables. Any other name is allowed, even a similar one.
    #[test]
    fn pick_link_refuses_the_plugins_group_names() {
        let group = |name: &str| {
            state_with_link_map(
                "foo",
                vec![(
                    "deps",
                    Value::Map(HashMap::from([(
                        name.to_string(),
                        Value::List(vec![Value::String("//x:a".to_string())]),
                    )])),
                )],
            )
        };
        for (name, reserved) in [
            ("lib_example_com_foo", "lib_*"),
            ("Lib-fmt", "lib_*"),
            ("testmain", "testmain"),
            ("link_deps", "link_deps"),
            ("link-deps", "link_deps"),
        ] {
            let err = format!("{:#}", pick_link(&[group(name)], "foo").unwrap_err());
            assert!(
                err.contains(&format!("`link.deps` group `{name}` is reserved"))
                    && err.contains(&format!("uses `{reserved}`")),
                "{name}: {err}"
            );
        }
        for name in [
            "library",
            "lib",
            "gosdk2",
            "my_testmain",
            "link_deps2",
            "main",
        ] {
            pick_link(&[group(name)], "foo")
                .unwrap_or_else(|e| panic!("{name} is the user's: {e:#}"));
        }
    }

    #[test]
    fn pick_link_recursive_merges_deps_per_group() {
        let states = vec![
            with_recursive(state_with_link_map(
                "foo",
                vec![(
                    "deps",
                    Value::Map(HashMap::from([(
                        "assets".to_string(),
                        Value::List(vec![Value::String("//a:one".to_string())]),
                    )])),
                )],
            )),
            state_with_link_map(
                "foo/bar",
                vec![(
                    "deps",
                    Value::Map(HashMap::from([(
                        "assets".to_string(),
                        Value::List(vec![Value::String("//a:two".to_string())]),
                    )])),
                )],
            ),
        ];
        let link = pick_link(&states, "foo/bar").unwrap();
        // A group that both declare holds the ancestor's deps first, then the
        // package's own.
        assert_eq!(
            link.deps,
            BTreeMap::from([(
                "assets".to_string(),
                vec!["//a:one".to_string(), "//a:two".to_string()]
            )])
        );
    }

    #[test]
    fn pick_link_exact_package_only_by_default() {
        let states = vec![state_with_link_map(
            "foo",
            vec![("flags", Value::List(vec![Value::String("-s".to_string())]))],
        )];
        let link = pick_link(&states, "foo/bar").unwrap();
        assert!(
            link.flags.is_empty(),
            "non-recursive link must not leak to descendants"
        );
    }

    #[test]
    fn pick_link_recursive_accumulates_ancestor_and_self_flags() {
        let states = vec![
            with_recursive(state_with_link_map(
                "foo",
                vec![("flags", Value::List(vec![Value::String("-s".to_string())]))],
            )),
            state_with_link_map(
                "foo/bar",
                vec![("flags", Value::List(vec![Value::String("-w".to_string())]))],
            ),
        ];
        let link = pick_link(&states, "foo/bar").unwrap();
        // The ancestor's flag comes first, then the package's own.
        assert_eq!(link.flags, vec!["-s".to_string(), "-w".to_string()]);
    }

    #[test]
    fn pick_link_errors_on_unknown_key() {
        let states = vec![state_with_link_map(
            "foo",
            vec![("bogus", Value::Bool(true))],
        )];
        let err = pick_link(&states, "foo").unwrap_err();
        assert!(
            format!("{err:#}").contains("bogus"),
            "error must name the bad key"
        );
    }

    /// `test` may be a bool, which says nothing about settings. `link` may not:
    /// skipping one would drop its flags without a word.
    #[test]
    fn a_state_that_is_no_map() {
        let mut parent = state_with_test_map("", vec![("runner", Value::String("//x:y".into()))]);
        parent.state.insert("recursive".into(), Value::Bool(true));
        let mut own = state_with_test_map("foo", vec![]);
        own.state.insert("test".into(), Value::Bool(true));
        let env = pick_test_env(&[parent, own], "foo").expect("a bool is no mistake");
        assert_eq!(env.runner.as_deref(), Some("//x:y"));

        for value in [Value::String("-s".into()), Value::Bool(false)] {
            let mut state = state_with_link_map("foo", vec![]);
            state.state.insert("link".into(), value);
            let err = format!("{:#}", pick_link(&[state], "foo").unwrap_err());
            assert!(err.contains("expected a map"), "{err}");
        }
    }

    #[tokio::test]
    async fn list_excludes_test_targets_when_test_skip_set() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let ctoken = StdCancellationToken::new();
        let req = ListRequest {
            request_id: "test".to_string(),
            package: PkgBuf::from("pkg"),
            states: vec![
                with_recursive(state_with_test_skip("", true)),
                host_variant_state(),
            ],
            executor: test_executor(sandbox.path()),
        };
        let names: Vec<String> = p
            .list(req, &ctoken)
            .await
            .unwrap()
            .map(|r| r.unwrap().addr.name.clone())
            .collect();
        for name in TEST_TARGET_NAMES {
            assert!(
                !names.iter().any(|n| n == name),
                "test target {name} must not appear in list when test.skip=True: {names:?}"
            );
        }
        // The other targets are still listed.
        assert!(names.iter().any(|n| n == "build_lib"));
        assert!(names.iter().any(|n| n == "_golist"));
    }

    /// `list` gives *candidates*: only `go list` tells which targets a package
    /// really has, so `get` narrows them. But every candidate must be a name that
    /// this provider **owns**. A name that `get` always refuses would be in `heph
    /// query //...` for every package, and could never be built.
    #[tokio::test]
    async fn list_only_emits_names_the_provider_owns() {
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let names = provider_list(&p, "pkg").await;
        assert!(
            !names.is_empty(),
            "list must emit something for a go package"
        );
        for name in &names {
            assert!(
                is_known_go_target_name(name),
                "list emitted `{name}`, which `get` does not own: {names:?}"
            );
        }
    }

    /// `test` and `xtest` run the built binary, so `list` gives them only for the
    /// variants that match the host's `goos`/`goarch`. `build_test` and
    /// `build_xtest` can be cross-compiled, and are listed for *every* variant.
    #[tokio::test]
    async fn list_runnable_test_targets_only_for_host_variant() {
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();

        // Module root declares two variants: `host` (this machine) and `cross`
        // (host goos, a non-host goarch).
        let host = Value::Map(HashMap::from([
            ("goos".to_string(), Value::String(current_goos())),
            ("goarch".to_string(), Value::String(current_goarch())),
        ]));
        let cross = Value::Map(HashMap::from([
            ("goos".to_string(), Value::String(current_goos())),
            ("goarch".to_string(), Value::String("otherarch".into())),
        ]));
        let two = State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: HashMap::from([(
                "variants".to_string(),
                Value::Map(HashMap::from([
                    ("host".to_string(), host),
                    ("cross".to_string(), cross),
                ])),
            )]),
        };

        struct TwoVariantUniverse(State);
        impl ProviderExecutor for TwoVariantUniverse {
            fn result<'a>(
                &'a self,
                _addr: &'a Addr,
            ) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
                unimplemented!("list must not resolve results")
            }
            fn query<'a>(
                &'a self,
                _m: &'a hmodel::htmatcher::Matcher,
                _s: &'a [String],
            ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
                unimplemented!("list must not query")
            }
            fn states_under<'a>(
                &'a self,
                prefix: &'a PkgBuf,
            ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
                let states = if prefix.as_str().is_empty() {
                    vec![self.0.clone()]
                } else {
                    vec![]
                };
                Box::pin(async move { Ok(states) })
            }
        }

        let req = ListRequest {
            request_id: "test".to_string(),
            package: PkgBuf::from("pkg"),
            states: vec![two.clone()],
            executor: Arc::new(TwoVariantUniverse(two)),
        };
        let addrs: Vec<Addr> = p
            .list(req, &StdCancellationToken::new())
            .await
            .unwrap()
            .map(|r| r.unwrap().addr)
            .collect();

        let variants_of = |name: &str| -> Vec<String> {
            let mut v: Vec<String> = addrs
                .iter()
                .filter(|a| a.name == name)
                .filter_map(|a| a.args.get("v").cloned())
                .collect();
            v.sort();
            v
        };

        assert_eq!(
            variants_of("test"),
            vec!["host".to_string()],
            "runnable test must list only the host variant: {addrs:?}"
        );
        assert_eq!(
            variants_of("xtest"),
            vec!["host".to_string()],
            "runnable xtest must list only the host variant: {addrs:?}"
        );
        assert_eq!(
            variants_of("build_test"),
            vec!["cross".to_string(), "host".to_string()],
            "build_test must list every variant: {addrs:?}"
        );
        assert_eq!(
            variants_of("build_xtest"),
            vec!["cross".to_string(), "host".to_string()],
            "build_xtest must list every variant: {addrs:?}"
        );
        // The bare `build` (no `@v`) is listed once, beside the `build@v=…` of
        // each variant.
        assert!(
            addrs
                .iter()
                .any(|a| a.name == "build" && !a.args.contains_key("v")),
            "magic bare build must be listed when a host variant exists: {addrs:?}"
        );
    }

    /// A bare `//pkg:build` of a `main` package resolves to a `group` of
    /// `build@v=NAME`, where NAME is the variant that matches the host.
    #[tokio::test]
    async fn magic_build_returns_group_forwarding_to_host_variant() {
        require_go!();
        let sandbox = copy_fixture("with_dep"); // `cmd` is `package main`
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let addr = Addr::new(PkgBuf::from("cmd"), "build".to_string(), Default::default());
        let resp = provider_get(&p, addr).await.expect("magic build resolves");
        let spec = resp.target_spec;
        assert_eq!(spec.driver, "group");
        let deps = match spec.config.get("deps") {
            Some(Value::List(v)) => v,
            other => panic!("group deps must be a list, got: {other:?}"),
        };
        assert_eq!(
            deps,
            &vec![Value::String("//cmd:build@v=host".into())],
            "magic build must forward to the host variant"
        );
    }

    /// When no variant matches the host's os/arch, the bare `build` does not
    /// resolve: it has no target to group. This is checked before `go list`.
    #[tokio::test]
    async fn magic_build_not_found_without_host_variant() {
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let cross = State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: HashMap::from([(
                "variants".to_string(),
                Value::Map(HashMap::from([(
                    "cross".to_string(),
                    Value::Map(HashMap::from([
                        ("goos".to_string(), Value::String(current_goos())),
                        ("goarch".to_string(), Value::String("otherarch".into())),
                    ])),
                )])),
            )]),
        };
        let req = GetRequest {
            request_id: "test".to_string(),
            addr: Addr::new(PkgBuf::from("cmd"), "build".to_string(), Default::default()),
            states: vec![cross],
            executor: test_executor(sandbox.path()),
        };
        let res = p.get(req, &StdCancellationToken::new()).await;
        assert!(
            matches!(res, Err(GetError::NotFound)),
            "magic build must NotFound when no host variant exists"
        );
    }

    /// The bare `build` of a package that is NOT main (a library, or a directory
    /// that holds only sub-packages) must itself be `NotFound`, as `build@v=…` is.
    /// The codegen and query walks then skip it. A `group` whose `build@v=…` dep
    /// does not resolve would fail those walks with `target not found` for another
    /// addr.
    #[tokio::test]
    async fn magic_build_not_found_for_non_main_package() {
        require_go!();
        let sandbox = copy_fixture("with_dep"); // `lib` is a library (package lib)
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let addr = Addr::new(PkgBuf::from("lib"), "build".to_string(), Default::default());
        let res = provider_get(&p, addr).await;
        assert!(
            matches!(res, Err(GetError::NotFound)),
            "magic build on a non-main package must NotFound"
        );
    }

    /// Unknown addr args name no target. `build@goos=…,goarch=…`, the form from
    /// before variants existed, must NOT resolve as the bare `build`, with its args
    /// ignored. It is `NotFound`, not an error: older caches hold entries under
    /// such addrs, and `heph tool gc` deletes an entry only when its addr is not
    /// found.
    #[tokio::test]
    async fn unknown_build_addr_arg_is_rejected() {
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let addr = Addr::new(
            PkgBuf::from("cmd"),
            "build".to_string(),
            std::collections::BTreeMap::from([
                ("goos".to_string(), "linux".to_string()),
                ("goarch".to_string(), "amd64".to_string()),
            ]),
        );
        match provider_get(&p, addr).await {
            Err(GetError::NotFound) => {}
            Err(GetError::Other(e)) => panic!("expected NotFound, got an error: {e:#}"),
            Ok(_) => panic!("expected NotFound, got Ok"),
        }
    }

    /// Unknown args are rejected on targets other than `build` too.
    #[tokio::test]
    async fn unknown_addr_arg_rejected_on_build_lib() {
        let sandbox = copy_fixture("with_dep");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let addr = Addr::new(
            PkgBuf::from("lib"),
            "build_lib".to_string(),
            std::collections::BTreeMap::from([
                ("v".to_string(), "host".to_string()),
                ("bogus".to_string(), "x".to_string()),
            ]),
        );
        match provider_get(&p, addr).await {
            Err(GetError::NotFound) => {}
            Err(GetError::Other(e)) => panic!("expected NotFound, got an error: {e:#}"),
            Ok(_) => panic!("expected NotFound, got Ok"),
        }
    }

    #[tokio::test]
    async fn get_returns_not_found_for_test_targets_when_test_skip_set() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let ctoken = StdCancellationToken::new();
        for name in ["test", "build_test", "xtest", "build_xtest"] {
            let req = GetRequest {
                request_id: "test".to_string(),
                addr: make_addr("pkg", name),
                states: vec![
                    with_recursive(state_with_test_skip("", true)),
                    host_variant_state(),
                ],
                executor: test_executor(sandbox.path()),
            };
            let res = p.get(req, &ctoken).await;
            assert!(
                matches!(res, Err(GetError::NotFound)),
                "get({name}) must return NotFound when test.skip=True"
            );
        }
    }

    #[tokio::test]
    async fn get_build_test_still_works_when_test_skip_false_overrides() {
        require_go!();
        let sandbox = copy_fixture("with_test");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let ctoken = StdCancellationToken::new();
        let req = GetRequest {
            request_id: "test".to_string(),
            addr: make_addr("pkg", "build_test"),
            states: vec![
                with_recursive(state_with_test_skip("", true)),
                state_with_test_skip("pkg", false),
                host_variant_state(),
            ],
            executor: test_executor(sandbox.path()),
        };
        let res = p.get(req, &ctoken).await;
        assert!(res.is_ok(), "deeper test.skip=False must override");
    }

    fn extract_srcfiles(resp: &GetResponse) -> Vec<String> {
        let deps = match resp.target_spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("deps not a map"),
        };
        match deps.get("srcfiles").unwrap() {
            Value::List(l) => l
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    _ => panic!("srcfiles entry not a string"),
                })
                .collect(),
            _ => panic!("srcfiles not a list"),
        }
    }

    #[tokio::test]
    async fn golist_root_package_keeps_an_exact_go_src_query_scope() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let req = GetRequest {
            request_id: "test".to_string(),
            addr: make_addr("", "_golist"),
            states: vec![host_variant_state()],
            executor: Arc::new(GoListTestExecutor {
                workspace_root: sandbox.path().to_path_buf(),
                source_map: HashMap::new(),
                states: vec![host_variant_state()],
            }),
        };
        let resp = p.get(req, &StdCancellationToken::new()).await.unwrap();
        let srcfiles = extract_srcfiles(&resp);
        let go_src_query = srcfiles
            .iter()
            .find(|s| s.contains("label(go_src)"))
            .expect("go_src query addr present");
        // This fixture's go package is the *root* package. Its subtree is the whole
        // workspace, with the synthetic `//@heph/…` packages, so its scope is the
        // package alone. The scope of every other package is its subtree (see
        // `default_scope`).
        assert!(
            !go_src_query.contains("..."),
            "the root package must keep an exact scope, got: {go_src_query}"
        );
        // `tree_output` keeps only the targets whose codegen output is in *this*
        // package: no other target of the scope is a source of it.
        assert!(
            go_src_query.contains("tree_output("),
            "go_src query must carry tree_output, got: {go_src_query}"
        );
    }

    #[tokio::test]
    async fn golist_codegen_root_widens_go_src_query_and_appends_deps() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let mut state_map = HashMap::new();
        state_map.insert("go_codegen_root".to_string(), Value::Bool(true));
        state_map.insert(
            "go_codegen_deps".to_string(),
            Value::List(vec![Value::String("//codegen:gen".to_string())]),
        );
        let state = State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: state_map,
        };
        let req = GetRequest {
            request_id: "test".to_string(),
            addr: make_addr("", "_golist"),
            states: vec![state, host_variant_state()],
            executor: Arc::new(GoListTestExecutor {
                workspace_root: sandbox.path().to_path_buf(),
                source_map: HashMap::new(),
                states: vec![host_variant_state()],
            }),
        };
        let resp = p.get(req, &StdCancellationToken::new()).await.unwrap();
        let srcfiles = extract_srcfiles(&resp);
        let go_src_query = srcfiles
            .iter()
            .find(|s| s.contains("label(go_src)"))
            .expect("go_src query addr present");
        // codegen_root widens the scope to a `/...` (here root `//...`) prefix.
        assert!(
            go_src_query.contains("..."),
            "codegen_root must widen to a package prefix, got: {go_src_query}"
        );
        assert!(
            srcfiles.iter().any(|s| s == "//codegen:gen"),
            "go_codegen_deps must be appended to srcfiles, got: {srcfiles:?}"
        );
    }

    #[test]
    fn compute_embed_src_addrs_has_label_query_and_appends_deps() {
        let mut state_map = HashMap::new();
        state_map.insert(
            "go_embed_deps".to_string(),
            Value::List(vec![Value::String("//ui:dist".to_string())]),
        );
        let states = vec![State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: state_map,
        }];
        let addrs = compute_embed_src_addrs("pkg", &states).unwrap();
        assert!(
            addrs
                .iter()
                .any(|s| s.contains("label(go_embed_src)") && s.contains("tree_output(")),
            "must query go_embed_src tree outputs: {addrs:?}"
        );
        assert!(
            addrs.iter().any(|s| s == "//ui:dist"),
            "go_embed_deps must be appended: {addrs:?}"
        );
    }

    // The engine evaluates `&&` from left to right, so the cheapest term must come
    // first. The scope needs only the addr, `label` needs `get_spec`, and
    // `tree_output` needs `get_def`.
    #[test]
    fn source_set_queries_order_label_before_tree_output() {
        let go_src = compute_pkg_src_addrs("pkg", &[])
            .unwrap()
            .into_iter()
            .find(|s| s.contains("label(go_src)"))
            .expect("go_src query present");
        assert!(
            go_src.find("label(go_src)").unwrap() < go_src.find("tree_output(").unwrap(),
            "go_src query must check label before tree_output: {go_src}"
        );

        let embed = compute_embed_src_addrs("pkg", &[])
            .unwrap()
            .into_iter()
            .find(|s| s.contains("label(go_embed_src)"))
            .expect("go_embed_src query present");
        assert!(
            embed.find("label(go_embed_src)").unwrap() < embed.find("tree_output(").unwrap(),
            "go_embed_src query must check label before tree_output: {embed}"
        );
    }

    /// The source query of a package covers its subtree, so it finds a generator in
    /// a sub-package. That of the root package does not: its subtree is the whole
    /// workspace, with the synthetic `//@heph/…` packages of the providers.
    #[test]
    fn default_scope_is_the_subtree_except_at_the_root() {
        assert_eq!(default_scope("app"), "//app/...");
        assert_eq!(
            default_scope("mgmt/go/cmd/exporter/rest"),
            "//mgmt/go/cmd/exporter/rest/..."
        );
        assert_eq!(default_scope(""), "//");
    }

    /// Pins the exact addr strings of both source lanes and the static embed
    /// glob. They reach `_golist`'s and `build_lib`'s def hashes, so a change to
    /// any byte of them invalidates every Go target.
    #[test]
    fn source_lane_addrs_are_byte_stable() {
        fn state(pkg: &str, entries: &[(&str, Value)]) -> State {
            State {
                package: PkgBuf::from(pkg),
                provider: "go".to_string(),
                state: entries
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            }
        }
        let list = |s: &str| Value::List(vec![Value::String(s.to_string())]);
        let states = vec![
            state(
                "",
                &[
                    ("go_codegen_deps", list("//shallow:gen")),
                    ("go_embed_deps", list("//shallow:dist")),
                ],
            ),
            state(
                "app",
                &[
                    ("go_codegen_root", Value::Bool(true)),
                    ("go_codegen_deps", list("//app:gen")),
                ],
            ),
            state("app/sub", &[("go_codegen_root", Value::Bool(false))]),
        ];

        // Scope from the deepest codegen root (`app`, not the `false` one at
        // `app/sub`); deps from the deepest state carrying each key.
        assert_eq!(
            compute_pkg_src_addrs("app/sub", &states).unwrap(),
            [
                r#"//@heph/fs:glob@e="**/*.go,**/go.mod,**/go.sum",p=app/sub/**/*"#,
                r#"//@heph/query:query@exclude_provider=go,expr="//app/... && label(go_src) && tree_output(app/sub)""#,
                "//app:gen",
            ]
        );
        assert_eq!(
            compute_embed_src_addrs("app/sub", &states).unwrap(),
            [
                r#"//@heph/query:query@exclude_provider=go,expr="//app/... && label(go_embed_src) && tree_output(app/sub)""#,
                "//shallow:dist",
            ]
        );
        assert_eq!(
            compute_pkg_src_addrs("", &[]).unwrap(),
            [
                r#"//@heph/fs:glob@e="**/*.go,**/go.mod,**/go.sum",p=**/*"#,
                r#"//@heph/query:query@exclude_provider=go,expr="// && label(go_src) && tree_output()""#,
            ]
        );
        assert_eq!(
            compute_embed_src_addrs("", &[]).unwrap(),
            [
                r#"//@heph/query:query@exclude_provider=go,expr="// && label(go_embed_src) && tree_output()""#
            ]
        );
        assert_eq!(
            compute_pkg_src_addrs("lib[x]", &[]).unwrap(),
            [
                r#"//@heph/fs:glob@e="**/*.go,**/go.mod,**/go.sum",p="lib\\[x\\]/**/*""#,
                r#"//@heph/query:query@exclude_provider=go,expr="//lib[x]/... && label(go_src) && tree_output(lib[x])""#,
            ]
        );
        assert_eq!(
            pkg_static_embed_glob_addr("app/sub"),
            "//@heph/fs:glob@e=**/*.go,p=app/sub/**/*"
        );
        assert_eq!(
            pkg_static_embed_glob_addr(""),
            "//@heph/fs:glob@e=**/*.go,p=**/*"
        );
        assert_eq!(
            pkg_static_embed_glob_addr("lib[x]"),
            // `[`/`]` are quoted since param values round-trip every address
            // parser, so a package path holding them prints once differently.
            r#"//@heph/fs:glob@e=**/*.go,p="lib\\[x\\]/**/*""#
        );
    }

    #[test]
    fn compute_pkg_src_addrs_excludes_go_embed_src_lane() {
        // `_golist` takes the `go_src` targets but never the `go_embed_src` ones, so
        // a slow asset build (e.g. a frontend bundle) never blocks `go list` or a
        // query.
        let addrs = compute_pkg_src_addrs("pkg", &[]).unwrap();
        assert!(
            addrs.iter().any(|s| s.contains("label(go_src)")),
            "go_src lane must be present in golist srcfiles: {addrs:?}"
        );
        assert!(
            !addrs.iter().any(|s| s.contains("go_embed_src")),
            "golist srcfiles must NOT reference the go_embed_src lane: {addrs:?}"
        );
    }

    // No target of the go provider has the label `go_src`, `go_embed_src` or
    // `go_test_data`: only codegen targets in BUILD files do. So the queries for
    // these labels must exclude the `go` provider. Otherwise a query would resolve
    // the specs of the provider's own targets, with the golist and std graph, only
    // to reject them on the label. It would also call `get_spec` again for the addr
    // that is being resolved.
    #[test]
    fn label_queries_exclude_the_go_provider() {
        let exclude = format!("{}=go", hplugin_query::pluginquery::EXCLUDE_PROVIDER_ARG);

        let src = compute_pkg_src_addrs("pkg", &[]).unwrap();
        let go_src = src
            .iter()
            .find(|s| s.contains("label(go_src)"))
            .expect("go_src query present");
        assert!(
            go_src.contains(&exclude),
            "go_src query must exclude the go provider: {go_src}"
        );

        let embed = compute_embed_src_addrs("pkg", &[]).unwrap();
        let go_embed = embed
            .iter()
            .find(|s| s.contains("label(go_embed_src)"))
            .expect("go_embed_src query present");
        assert!(
            go_embed.contains(&exclude),
            "go_embed_src query must exclude the go provider: {go_embed}"
        );

        let data = go_test_data_query_addr("pkg").format();
        assert!(
            data.contains(&exclude),
            "go_test_data query must exclude the go provider: {data}"
        );
    }

    // `_golist` gets `go.mod` and `go.sum` from `_go_mod`, as `fs:file` deps. If the
    // glob for non-Go files had them too, two deps would write the same sandbox
    // file, which is an output collision.
    #[test]
    fn compute_pkg_src_addrs_glob_excludes_module_files() {
        let addrs = compute_pkg_src_addrs("", &[]).unwrap();
        let glob = addrs
            .iter()
            .find(|s| s.contains(":glob@"))
            .expect("non-go glob present in golist srcfiles");
        assert!(
            glob.contains("**/go.mod"),
            "glob must exclude go.mod: {glob}"
        );
        assert!(
            glob.contains("**/go.sum"),
            "glob must exclude go.sum: {glob}"
        );
    }

    // An ancestor's BUILD file can declare `go_codegen_deps` without
    // `go_codegen_root=true`. The `_golist` of a descendant must still get those
    // deps. Without them the codegen target does not run, and `_golist` of a
    // directory that holds only generated files fails with NoGoFilesError.
    #[tokio::test]
    async fn golist_appends_codegen_deps_without_root_marker() {
        require_go!();
        let sandbox = copy_fixture("simple_lib");
        let p = Provider::new(sandbox.path().to_path_buf(), test_runtime()).unwrap();
        let mut state_map = HashMap::new();
        state_map.insert(
            "go_codegen_deps".to_string(),
            Value::List(vec![Value::String("//codegen:gen".to_string())]),
        );
        let state = State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: state_map,
        };
        let req = GetRequest {
            request_id: "test".to_string(),
            addr: make_addr("", "_golist"),
            states: vec![state, host_variant_state()],
            executor: Arc::new(GoListTestExecutor {
                workspace_root: sandbox.path().to_path_buf(),
                source_map: HashMap::new(),
                states: vec![host_variant_state()],
            }),
        };
        let resp = p.get(req, &StdCancellationToken::new()).await.unwrap();
        let srcfiles = extract_srcfiles(&resp);
        assert!(
            srcfiles.iter().any(|s| s == "//codegen:gen"),
            "go_codegen_deps must be appended even without go_codegen_root, got: {srcfiles:?}"
        );
    }

    /// The state schema the LSP checks against takes every shape the state
    /// parsers do: an `inherit`-only variant with no `goos`/`goarch`, a bare
    /// string for a `parse_strings` list, and exactly the buildmodes
    /// `BuildMode::parse` knows.
    #[test]
    fn state_schema_accepts_what_the_state_parsers_accept() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let p = Provider::new(tmp.path().to_path_buf(), test_runtime()).expect("provider");
        let schema = p.go_state_schema().expect("schema");
        let ty = |name: &str| {
            schema
                .fields
                .iter()
                .find(|f| f.name == name)
                .unwrap_or_else(|| panic!("no state field {name}"))
                .ty
                .clone()
        };
        let s = |v: &str| Value::String(v.to_string());
        let m = |pairs: Vec<(&str, Value)>| {
            Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
        };

        let variants = m(vec![
            (
                "base",
                m(vec![
                    ("goos", s("linux")),
                    ("goarch", s("amd64")),
                    ("buildmode", s("pie")),
                ]),
            ),
            (
                "child",
                m(vec![("inherit", s("base")), ("tags", s("netgo"))]),
            ),
        ]);
        // The provider resolves it, so the schema must not flag it.
        let state = State {
            package: PkgBuf::from(""),
            provider: "go".to_string(),
            state: HashMap::from([("variants".to_string(), variants.clone())]),
        };
        variant::build_universe(&[state]).expect("inherit-only variant resolves");
        assert!(
            ty("variants").matches(&variants),
            "{}",
            ty("variants").render()
        );

        let ParamType::Map(variant_struct) = ty("variants") else {
            panic!("variants is a map");
        };
        let ParamType::Struct(fields) = *variant_struct else {
            panic!("a variant is a struct");
        };
        let buildmode = &fields
            .iter()
            .find(|f| f.name == "buildmode")
            .expect("buildmode")
            .ty;
        assert_eq!(buildmode.literals(), factors::BuildMode::NAMES.to_vec());
        assert!(!buildmode.matches(&s("c-archive")));

        let test = m(vec![
            ("pre_run", s("echo hi")),
            ("pass_env", s("HOME")),
            ("runtime_pass_env", s("TERM")),
        ]);
        let state = State {
            package: PkgBuf::from("p"),
            provider: "go".to_string(),
            state: HashMap::from([("test".to_string(), test.clone())]),
        };
        let env = pick_test_env(&[state], "p").expect("bare strings parse");
        assert_eq!(env.pre_run, vec!["echo hi".to_string()]);
        assert!(ty("test").matches(&test), "{}", ty("test").render());

        // A mistake in `gen` breaks only `test_gen`, so the editor is where
        // most people meet it: a wrong key must be flagged at any depth.
        let generated = |keys: Vec<(&str, Value)>| m(vec![("gen", m(keys))]);
        let good = generated(vec![
            ("env", m(vec![("UPDATE", s("1"))])),
            ("variants", m(vec![("oss", m(vec![("out", s("a.txt"))]))])),
        ]);
        assert!(ty("test").matches(&good), "{}", ty("test").render());
        let typo = generated(vec![("outs", s("a.txt"))]);
        assert_eq!(
            ty("test").describe_mismatch(&typo),
            "map (`gen.outs`: unknown field)"
        );
        let typo = generated(vec![(
            "variants",
            m(vec![("oss", m(vec![("outs", s("a.txt"))]))]),
        )]);
        assert_eq!(
            ty("test").describe_mismatch(&typo),
            "map (`gen.variants.oss.outs`: unknown field)"
        );
        assert!(ty("link").matches(&m(vec![("flags", s("-s"))])));
        assert!(ty("go_embed_deps").matches(&s("//assets:bundle")));
    }
}
