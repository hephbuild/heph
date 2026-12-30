//! `go_lint` — per-package go/analysis driver producing serialized facts.
//!
//! Mirrors [`crate::plugingo::driver_compile`] but instead of `go tool compile`
//! it runs the hermetic `heph-govet` binary (an `x/tools` unitchecker, built as
//! an ordinary Go target and staged read-only). It analyzes exactly ONE package:
//!
//!   - dep type info  → export data, via the `lib_*` dep groups (identical
//!     wiring to `go_compile`'s importcfg): a non-std dep's `.x`, std's `.a`;
//!   - dep facts      → each dep's `lint.facts`, via the `facts_*` dep groups;
//!   - own facts out  → `lint.facts` (the `facts` output group), consumed by
//!     dependents;
//!   - diagnostics    → `lint-report.json` (the `report` output group), gated by
//!     a separate cheap target so facts are produced/cached even when a package
//!     currently has findings.
//!
//! Two user-facing targets sit on that one analyze unit:
//!
//!   - `lint-check` (`go_lint_gate`) — the read-only checker: consumes the report,
//!     fails on findings, writes nothing;
//!   - `lint` (`go_lint_fix`) — the fixer: applies the report's suggested fixes
//!     back into the sources (`codegen=in_place`).
//!
//! This is the nogo model. Per-package caching falls out of the engine's
//! content-hashing of inputs: a package re-lints only when its own sources, a
//! dep's archive, or a dep's facts change. Interprocedural analyzers (printf
//! wrappers, lostcancel, …) keep full fidelity because facts cross the boundary —
//! which export-data-only linting cannot do.

use crate::plugingo::deps::{DepGroups, DepShape, dep_inputs};
use crate::plugingo::driver_lint_inspect::{LINT_INSPECT_TARGET, LINT_INSPECT_TEXT_GROUP};
use crate::plugingo::driver_lint_std_facts::{
    STD_FACTS_GROUP, is_std_facts_addr, staged_std_facts_path,
};
use crate::plugingo::parse_util::{def_hash, pkg_outputs};
use crate::plugingo::tool_log::{ProcessGroup, ToolLog, echo_failure, run_captured};
use anyhow::Context;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hdriver_support::run_log::Streams;
use hplugin::driver::targetdef::path::CodegenMode;
use hplugin::driver::targetdef::{CacheConfig, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse, TargetAddr,
};
use hplugin::htspec::Spec;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Output filenames (package-relative). Kept in sync between [`build_lint_spec`]
/// (the declared outputs) and [`GoLintDriver::run`] (where they are written).
pub(super) const LINT_FACTS: &str = "lint.facts";
const LINT_REPORT: &str = "lint-report.json";

/// Per-input `unpack_root` for the `report` dep group.
///
/// The gate and the fixer consume one `_lint-analyze` report **per variant**, and
/// every one of those targets lives in the *same package* and names its output
/// `lint-report.json` — so they all resolve to the same sandbox path and
/// `detect_output_collisions` (correctly) rejects the target. Give each report
/// its own unpack root so they land side by side instead. Both drivers read the
/// staged paths out of the per-input list file, so where they land is immaterial
/// to them.
///
/// (The `facts_*` groups don't need this: those reports come from *different*
/// packages, so their paths already differ.)
pub(super) fn report_unpack_root(i: usize) -> String {
    format!("lint_report_{i}")
}

/// The inputs of a report consumer (the gate and the fixer), from its `deps`.
///
/// - Each `report` dep gets its own [`report_unpack_root`].
/// - The golangci `config` is a hash-only input: it re-keys the target on any
///   `.golangci.yml` change without staging the file (neither consumer reads it;
///   they only consume the analyze report).
/// - Every other dep is staged as usual.
/// - The reports are ordered: each is of the build at its position, and is
///   unpacked in a directory of its own.
fn report_consumer_inputs(
    deps: &HashMap<String, Vec<String>>,
    pkg: &hmodel::htpkg::PkgBuf,
) -> anyhow::Result<(Vec<hplugin::driver::targetdef::Input>, DepGroups)> {
    dep_inputs(deps, pkg, &["report"], |group, i| DepShape {
        annotations: if group == "report" {
            BTreeMap::from([("unpack_root".to_string(), report_unpack_root(i))])
        } else {
            BTreeMap::new()
        },
        runtime: group != "config",
    })
}

/// Read and parse every staged `report` of a report consumer, one per analyze
/// unit (the `report` deps), in declaration order, and keep the ones
/// golangci-lint would lint ([`select_reports`]). The `i`-th report dep is of
/// build `builds[i]` (none given: one build). `driver` names the consumer in
/// the error when none is staged.
pub(super) fn read_reports(
    deps: &DepGroups,
    builds: &[String],
    req: &ManagedRunRequest<'_, '_>,
    driver: &str,
) -> anyhow::Result<SelectedReports> {
    let mut staged = Vec::new();
    for (i, paths) in deps
        .staged_paths_by_dep(req, "report")?
        .into_iter()
        .enumerate()
    {
        let build = builds.get(i).cloned().unwrap_or_default();
        for p in paths {
            let json = std::fs::read(&p).with_context(|| format!("read lint report {p}"))?;
            let report = parse_report(&json).with_context(|| format!("{driver}: read {p}"))?;
            staged.push(StagedReport {
                build: build.clone(),
                report,
            });
        }
    }
    if staged.is_empty() {
        anyhow::bail!("{driver}: no lint report staged");
    }
    select_reports(staged)
}

/// Dep group carrying the `heph-govet` unitchecker binary.
pub(super) const GOVET_TOOL_GROUP: &str = "govet_tool";

/// Dep group prefix for a dependency's serialized facts (parallel to the
/// `lib_*` archive groups). `"github.com/foo/bar"` → `"facts_github_com_foo_bar"`.
pub(super) fn import_path_to_facts_group(import_path: &str) -> String {
    let sanitized: String = import_path
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("facts_{sanitized}")
}

pub struct GoLintDriver {
    /// Default exec runner for this driver's tool, from the plugin's `runner:`
    /// option in the config yaml. A target's own `runner` field overrides it,
    /// and `"local"` there opts back out. See [`crate::plugingo::runner`].
    default_runner: Option<String>,
    /// The platform a pinned SDK runs on (its address's `os`/`arch`), for
    /// the D15 toolchain.
    host: crate::plugingo::toolchain::HostPlatform,
}

impl GoLintDriver {
    pub fn new() -> Self {
        Self {
            default_runner: None,
            host: crate::plugingo::toolchain::HostPlatform::current(),
        }
    }

    /// Parse as though running on `host`, so a pinned def hash holds on any
    /// machine.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_host(mut self, host: crate::plugingo::toolchain::HostPlatform) -> Self {
        self.host = host;
        self
    }

    /// Set the driver-wide default runner (the plugin's `runner:` option).
    /// `None` and `Some("local")` both mean "spawn on the host".
    #[must_use]
    pub fn with_default_runner(mut self, runner: Option<String>) -> Self {
        self.default_runner = runner;
        self
    }
}

impl Default for GoLintDriver {
    fn default() -> Self {
        Self::new()
    }
}

/// Config for a `go_lint` target (engine-generated by the Go provider).
#[derive(Spec)]
struct GoLintSpec {
    /// Import path of the package under analysis (cfg `ImportPath`).
    #[spec(required)]
    import_path: String,
    /// Target GOOS.
    #[spec(required)]
    goos: String,
    /// Target GOARCH.
    #[spec(required)]
    goarch: String,
    /// Go toolchain selector of the variant. Keys the target; not what the
    /// analysis reads (that is `module_go_version`).
    #[spec(required)]
    go_version: String,
    /// The package's module `go` line, as on `go.compile`: absent with no
    /// module, empty with no `go` line. Its language form
    /// is the cfg `GoVersion` analyzers gate on (`printf`'s `%d` of a pointer
    /// reports only for files at go1.27 or later).
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    module_go_version: Option<String>,
    /// golangci-lint's `run.go` for the module (heph-govet's `-heph-run-go`):
    /// go.mod's `toolchain` name, else `go` plus its `go` line, as written
    /// (`go1.22.5`). Empty: heph-govet falls back to the cfg's `GoVersion`.
    run_go: String,
    /// Variant build tags (affect which files are analyzed).
    build_tags: Vec<String>,
    /// Variant `GOEXPERIMENT` values (sorted).
    goexperiment: Vec<String>,
    /// `CGO_ENABLED` for these coordinates (see `factors::cgo_enabled_value`).
    cgo_enabled: bool,
    /// Path of the module the package belongs to (cfg `ModulePath`): musttag,
    /// gci and gomoddirectives read it, and would otherwise ask `go`.
    #[spec(required)]
    module_path: String,
    /// The module root's workspace-relative directory (empty at the workspace
    /// root): heph-govet's working directory (`-heph-module-dir`), where the
    /// config's relative paths resolve, whatever the config enables.
    module_dir: String,
    /// Which unit of the package this is: `plain` (the default), `test` (the
    /// package with its `_test.go` files) or `xtest` (its external `_test`
    /// package). Passed to heph-govet, which records it in the report so the
    /// gate can pick the variants golangci-lint would lint (spec A3).
    variant: String,
    /// Import paths of the transitive libs, deterministic order — each maps to a
    /// `lib_<sanitized>` dep group (archive, for type info) and, when the dep is
    /// itself linted, a `facts_<sanitized>` group (its serialized facts).
    import_paths: Vec<String>,
    /// The standard imports whose facts come from the std facts target (the
    /// `std_facts` dep group, one directory for all of them).
    std_facts_imports: Vec<String>,
    /// The Go toolchain selector (a version, `host`, or a target address)
    /// staged for the linters that read GOROOT or go.mod (spec D15). Empty:
    /// none is staged. Set together with a `go_mod` dep group.
    gotool: String,
    /// A launcher toolchain's probe record (D27), for `gotool`.
    toolchain_probe: Option<Deferred<String>>,
    /// Dependencies, grouped by name → list of target addresses.
    deps: HashMap<String, Vec<String>>,
    /// Declared outputs, grouped by name → list of output paths.
    out: HashMap<String, Vec<String>>,
    /// Exec runner this tool runs under: a target address producing a
    /// `runner.json`, so the tool runs inside a described environment (a devenv
    /// shell, a container) instead of on the bare host. Absent, or the literal
    /// `"local"`, spawns here as before. A hashed dependency, so changing the
    /// environment re-keys this target.
    runner: String,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

/// The toolchain a `go.lint` stages for D15's linters.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct LintToolchain {
    gotool: String,
    /// Only whether it is set reaches the hash (D35).
    toolchain_probe: Option<Deferred<String>>,
}

/// Dep group of the module's go.mod, staged with the D15 toolchain.
pub(crate) const GO_MOD_GROUP: &str = "go_mod";
/// Dep group of the files the config names (D18).
pub(crate) const NAMED_FILES_GROUP: &str = "named";

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct GoLintDef {
    import_path: String,
    goos: String,
    goarch: String,
    go_version: String,
    /// The cfg `GoVersion` (`go1.21`), from the module's `go` line; `None`
    /// with no module, where heph-govet keeps go/types' own default.
    lang: Option<String>,
    /// Left out of the raw def and the hash when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    run_go: String,
    build_tags: Vec<String>,
    goexperiment: Vec<String>,
    cgo_enabled: bool,
    module_path: String,
    /// The module root, workspace-relative: `-heph-module-dir`.
    #[serde(default)]
    module_dir: String,
    variant: LintVariant,
    import_paths: Vec<String>,
    #[serde(default)]
    std_facts_imports: Vec<String>,
    /// D15: the toolchain staged for the linters that read GOROOT or go.mod.
    /// `None`, and then left out of the raw def and the hash, so a module
    /// whose config enables none of them keeps its key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    toolchain: Option<LintToolchain>,
    /// Exec runner for this target's tool. Deliberately absent from `Hash` —
    /// see `plugingo::runner`: it reaches the cache key through the hashout of
    /// the input `parse` emits, exactly as a `hash_dep` does.
    runner: Option<TargetAddr>,
    /// Deliberately absent from `Hash`: see [`DepGroups`].
    #[serde(default)]
    deps: DepGroups,
}

/// Bump to invalidate every cached `go_lint` result whenever the cfg shape or
/// the analyzer set baked into `heph-govet` changes in a way the binary's own
/// input hash does not already capture.
///
/// 2: the cfg `GoVersion` is the module's language, no longer the toolchain
/// selector's.
/// 3: the cfg carries `ModulePath`, heph-govet takes the `-heph-*` flags and
/// writes report v2.
/// 4: a standard import's facts come from the std facts directory
/// (`std_facts_imports`), not a per-package `_lint-facts`.
/// 5: every unit passes `-heph-module-dir` (`module_dir`), so heph-govet runs
/// at the module root whatever the config enables.
/// 6: no address of the toolchain in the hash.
const GO_LINT_FORMAT_VERSION: u32 = 6;

/// Hash `items` as a sorted view, with its length: their order means nothing
/// to the output, so it must not reach a key, though the provider's own order
/// is deterministic.
pub(super) fn hash_sorted<H: Hasher>(items: &[String], state: &mut H) {
    let mut sorted: Vec<&str> = items.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.len().hash(state);
    for s in sorted {
        s.hash(state);
    }
}

impl Hash for GoLintDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Every field by name, so a new one is hashed or says why not.
        let Self {
            import_path,
            goos,
            goarch,
            go_version,
            lang,
            run_go,
            build_tags,
            goexperiment,
            cgo_enabled,
            module_path,
            module_dir,
            variant,
            import_paths,
            std_facts_imports,
            toolchain,
            // Hashed inputs.
            runner: _,
            deps: _,
        } = self;
        GO_LINT_FORMAT_VERSION.hash(state);
        import_path.hash(state);
        goos.hash(state);
        goarch.hash(state);
        crate::plugingo::toolchain::hashed_gotool(go_version).hash(state);
        lang.hash(state);
        build_tags.hash(state);
        goexperiment.hash(state);
        // All three change findings: cgo files and `//go:build cgo`, musttag's
        // and gci's module, and which unit (with or without its tests) is linted.
        cgo_enabled.hash(state);
        module_path.hash(state);
        // Reaches the run's argv (`-heph-module-dir`), and moves the directory
        // the config's relative paths resolve against. The addr, import path
        // and module path already determine it, so it costs no extra miss.
        module_dir.hash(state);
        variant.as_str().hash(state);
        // Order-invariant, exactly as `go_compile` does.
        hash_sorted(import_paths, state);
        // Which imports read the std facts directory: the directory is one
        // input, so the files read from it are named here.
        hash_sorted(std_facts_imports, state);
        // `run.go`: linters gate on it (copyloopvar, intrange, revive's and
        // gosec's rules). Last and only when set, so the two shapes cannot
        // collide.
        if !run_go.is_empty() {
            run_go.hash(state);
        }
        // D15's toolchain, after a tag so it cannot collide with `run_go`; only
        // when staged, so other modules keep their key. Its content, go.mod's
        // and the named files' reach the key through their inputs' hashouts;
        // the probe only by whether one is read (D35).
        if let Some(LintToolchain {
            gotool,
            toolchain_probe,
        }) = toolchain
        {
            "toolchain".hash(state);
            crate::plugingo::toolchain::hashed_gotool(gotool).hash(state);
            toolchain_probe.is_some().hash(state);
        }
        // Sources, archives, facts and the govet binary arrive via inputs; the
        // engine hashes their content, so no per-file hashing here. A change to
        // the analyzer set changes the govet binary's bytes → its input hash →
        // this target's hash.
    }
}

/// The cfg's `GoVersion`: the module's language, as cmd/go's vet writes it
/// (D3). Empty with no module: heph-govet then keeps its go/types default.
/// Never the toolchain's version: lint stages no toolchain to read it from.
fn unitchecker_go_version(def: &GoLintDef) -> String {
    def.lang.clone().unwrap_or_default()
}

/// cfg.json schema understood by `golang.org/x/tools/go/analysis/unitchecker`.
/// Field names serialize to the PascalCase keys the Go side expects.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct UnitcheckerConfig {
    pub compiler: String,
    pub dir: String,
    pub import_path: String,
    pub module_path: String,
    pub go_version: String,
    pub go_files: Vec<String>,
    pub non_go_files: Vec<String>,
    pub ignored_files: Vec<String>,
    pub import_map: BTreeMap<String, String>,
    pub package_file: BTreeMap<String, String>,
    pub standard: BTreeMap<String, bool>,
    pub package_vetx: BTreeMap<String, String>,
    pub vetx_only: bool,
    pub vetx_output: String,
    pub succeed_on_typecheck_failure: bool,
}

#[async_trait]
impl ManagedDriver for GoLintDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "lint".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        GoLintSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let pkg = req.target_spec.addr.package.clone();
        let spec = GoLintSpec::from(&req.target_spec.config).context("parse go_lint config")?;

        // The sources are ordered, as the compile's: the type checker gets them
        // in the order they are declared in.
        let (mut inputs, deps) =
            dep_inputs(&spec.deps, &pkg, &[""], |group, _| unit_dep_shape(group))?;

        let (runner, runner_input) = super::runner::parse_runner_with_default(
            &spec.runner,
            self.default_runner.as_deref(),
            &pkg,
        )?;
        inputs.extend(runner_input);

        let toolchain = if spec.gotool.is_empty() {
            None
        } else {
            anyhow::ensure!(
                spec.deps.contains_key(GO_MOD_GROUP),
                "go.lint: `gotool` stages the toolchain for the go.mod linters, so it needs a \
                 `{GO_MOD_GROUP}` dep group"
            );
            inputs.push(crate::plugingo::toolchain::action_toolchain_input(
                &spec.gotool,
                self.host,
            )?);
            crate::plugingo::toolchain_probe::check_own_probe(
                spec.toolchain_probe.as_ref(),
                &spec.gotool,
                runner.as_ref(),
                &pkg,
            )?;
            Some(LintToolchain {
                gotool: spec.gotool,
                toolchain_probe: spec.toolchain_probe,
            })
        };

        let variant = LintVariant::parse(&spec.variant)?;
        let def = GoLintDef {
            toolchain,
            runner,
            import_path: spec.import_path,
            goos: spec.goos,
            goarch: spec.goarch,
            go_version: spec.go_version,
            lang: crate::plugingo::driver_compile::lang_flag(spec.module_go_version.as_deref())?,
            run_go: spec.run_go,
            build_tags: spec.build_tags,
            goexperiment: spec.goexperiment,
            cgo_enabled: spec.cgo_enabled,
            module_path: spec.module_path,
            module_dir: spec.module_dir,
            variant,
            import_paths: spec.import_paths,
            std_facts_imports: spec.std_facts_imports,
            deps,
        };

        let outputs = pkg_outputs(pkg.as_str(), &spec.out, &CodegenMode::None);
        let hash = def_hash("go_lint", &req.target_spec.addr, &def);

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs,
                outputs,
                cache: CacheConfig::on(true),
                hash,
                resources: spec.resources,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        mut req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let res = self.run_inner(&mut req, ctoken).await;
        // heph-govet's output is captured, not streamed: see `echo_failure`.
        echo_failure(&mut req, res).await
    }
}

/// heph-govet's arguments for one unit: its own `-heph-*` flags, then the
/// unitchecker cfg.
///
/// - `-heph-root`: the sandbox workspace root, so every path in the report is
///   workspace-relative (the gate and fixer run in other sandboxes).
/// - `-heph-variant`: which unit this is, recorded in the report (A3).
/// - `-heph-goos`/`-heph-goarch`/`-heph-cgo-enabled`/`-heph-goexperiment`: the
///   def's coordinates. heph-govet sets them in its own environment and
///   re-reads `go/build`'s defaults, so a runner's environment never reaches the
///   lint (A9/A13).
/// - `-heph-run-go`: golangci-lint's `run.go`, go.mod's `toolchain` name or
///   its `go` line with the patch the cfg's `GoVersion` drops. Only when set:
///   heph-govet refuses an empty value.
/// - `-heph-module-dir`: the module root in the sandbox, always: heph-govet
///   runs there, as golangci-lint runs at the module root, so the config's
///   relative paths resolve the same whatever linters it enables. No file is
///   staged for it.
/// - `-heph-goroot`/`-heph-gomod`/`-heph-gotmp`: D15's staged toolchain, the
///   staged go.mod and a scratch directory, only when the config enables a
///   linter that reads them. heph-govet pins the environment its `go` calls
///   see from these (GOROOT, PATH, GOFLAGS, GOPROXY=off, …).
fn govet_args(
    def: &GoLintDef,
    ws_root: &std::path::Path,
    cfg_path: &std::path::Path,
    go: Option<&LintGo>,
) -> Vec<OsString> {
    let flag = |name: &str, value: &str| OsString::from(format!("-heph-{name}={value}"));
    let mut root = OsString::from("-heph-root=");
    root.push(ws_root.as_os_str());
    let mut args = vec![
        root,
        flag("variant", def.variant.as_str()),
        flag("goos", &def.goos),
        flag("goarch", &def.goarch),
        flag("cgo-enabled", if def.cgo_enabled { "1" } else { "0" }),
        flag("goexperiment", &def.goexperiment.join(",")),
    ];
    if !def.run_go.is_empty() {
        args.push(flag("run-go", &def.run_go));
    }
    let mut module_dir = OsString::from("-heph-module-dir=");
    module_dir.push(module_dir_in(ws_root, &def.module_dir).as_os_str());
    args.push(module_dir);
    if let Some(go) = go {
        for (name, path) in [
            ("goroot", &go.goroot),
            ("gomod", &go.go_mod),
            ("gotmp", &go.tmp),
        ] {
            let mut arg = OsString::from(format!("-heph-{name}="));
            arg.push(path.as_os_str());
            args.push(arg);
        }
    }
    args.push(OsString::from(cfg_path.as_os_str()));
    args
}

/// The module root under `ws_root`: the workspace root itself for a module
/// there (an empty `module_dir`), without the trailing separator a join of ""
/// would leave.
fn module_dir_in(ws_root: &std::path::Path, module_dir: &str) -> std::path::PathBuf {
    if module_dir.is_empty() {
        ws_root.to_path_buf()
    } else {
        ws_root.join(module_dir)
    }
}

/// D15's staged paths for one run.
struct LintGo {
    goroot: std::path::PathBuf,
    go_mod: std::path::PathBuf,
    /// A sandbox directory for GOCACHE, GOPATH and GOMODCACHE.
    tmp: std::path::PathBuf,
}

impl GoLintDriver {
    /// Write the unitchecker config, run `heph-govet` over it, and keep its
    /// report and facts.
    async fn run_inner(
        &self,
        req: &mut ManagedRunRequest<'_, '_>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<()> {
        let def = req.request.target.def_de::<GoLintDef>();
        // D15's toolchain and go.mod. The GOROOT future is built before `req`
        // is borrowed mutably.
        let go = match &def.toolchain {
            None => None,
            Some(tc) => {
                let goroot = crate::plugingo::toolchain::resolve_consumer_toolchain(
                    req,
                    tc.toolchain_probe.as_ref(),
                );
                let go_mod = single_staged_path(req, &def.deps, GO_MOD_GROUP)
                    .context("locate the staged go.mod (go_mod dep not staged?)")?;
                Some((goroot, go_mod))
            }
        };
        let go = match go {
            None => None,
            Some((goroot, go_mod)) => {
                let tmp = req.sandbox_dir.join("govet-go");
                std::fs::create_dir_all(&tmp)
                    .with_context(|| format!("create {}", tmp.display()))?;
                Some(LintGo {
                    goroot: goroot.await?.goroot,
                    go_mod: go_mod.into(),
                    tmp,
                })
            }
        };
        let mut log = ToolLog::new(&mut req.request);
        let pkg_dir = &req.sandbox_pkg_dir;

        // The govet binary (single staged file in its group).
        let govet_bin = single_staged_path(req, &def.deps, GOVET_TOOL_GROUP)
            .context("locate staged heph-govet binary (govet_tool dep not staged?)")?;

        let UnitImports {
            package_file,
            import_map,
            package_vetx,
        } = unit_imports(req, &def.deps, &def.import_paths, &def.std_facts_imports)?;

        let go_files = def.deps.staged_paths(req, "")?;
        let vetx_output = pkg_dir.join(LINT_FACTS);

        let cfg = UnitcheckerConfig {
            compiler: "gc".to_string(),
            dir: pkg_dir.to_string_lossy().into_owned(),
            import_path: def.import_path.clone(),
            module_path: def.module_path.clone(),
            go_version: unitchecker_go_version(def),
            go_files,
            non_go_files: vec![],
            ignored_files: vec![],
            import_map,
            package_file,
            // We do not currently distinguish stdlib here; analyzers that special
            // -case the standard library will treat all deps as non-standard.
            standard: BTreeMap::new(),
            package_vetx,
            vetx_only: false,
            vetx_output: vetx_output.to_string_lossy().into_owned(),
            // A type-check failure is a real error for us — do not mask it.
            succeed_on_typecheck_failure: false,
        };

        let cfg_path = pkg_dir.join("unitchecker.cfg");
        std::fs::write(
            &cfg_path,
            serde_json::to_vec(&cfg).context("serialize unitchecker cfg")?,
        )
        .context("write unitchecker cfg")?;

        // `.golangci.yml` (if staged) selects which analyzers heph-govet runs.
        // It is a hashed input, so a config change re-keys this target and
        // re-lints. Passed by env because unitchecker rejects unknown flags.
        let mut env: HashMap<String, String> = HashMap::new();
        if let Ok(config_path) = single_staged_path(req, &def.deps, "config") {
            env.insert("HEPH_GOVET_GOLANGCI_CONFIG".to_string(), config_path);
        }

        // heph-govet writes facts to VetxOutput and the report (v2) to stdout,
        // exiting 0 even when findings exist. We capture that report; the gate
        // target decides pass/fail. This keeps facts produced and cached
        // regardless of findings.
        let report = exec_govet(
            std::path::Path::new(&govet_bin),
            govet_args(def, &req.sandbox_ws_dir, &cfg_path, go.as_ref()),
            &env,
            pkg_dir,
            &mut log,
            super::runner::runner_ref(&req.request, def.runner.as_ref()),
            ctoken,
        )
        .await?;
        // Checked here, where it is produced and before it is cached: a report
        // the gate and fixer would refuse (an older heph-govet's, or one with an
        // absolute sandbox path) fails this target instead of every consumer.
        let parsed = parse_report(&report).context("heph-govet wrote an unreadable report")?;
        anyhow::ensure!(
            parsed.meta.variant == def.variant,
            "heph-govet reported variant {:?} for a {:?} unit: {}",
            parsed.meta.variant.as_str(),
            def.variant.as_str(),
            REPORT_MISMATCH,
        );
        std::fs::write(pkg_dir.join(LINT_REPORT), report).context("write lint report")?;

        if !vetx_output.exists() {
            anyhow::bail!(
                "go_lint: heph-govet did not produce facts at {vetx_output:?} (cfg or analyzer error)"
            );
        }

        Ok(())
    }
}

/// The cfg's import maps of one analysis unit: each import path to its staged
/// archive (type info) and, when its group is staged, its staged facts
/// (interprocedural analysis input). Shared by `go.lint` and `go.lint_facts`.
pub(super) struct UnitImports {
    pub package_file: BTreeMap<String, String>,
    pub import_map: BTreeMap<String, String>,
    pub package_vetx: BTreeMap<String, String>,
}

/// How an analysis unit (`go.lint`, `go.lint_facts`) stages a dep group.
///
/// - The govet binary is staged read-only (one tool, shared, hardlinked) and
///   **per-file**: without that, staging symlinks the whole subtree in and
///   records only its root *directory* in the list file, so
///   `single_staged_path` would hand a directory to exec (EACCES). Per-file
///   staging hardlinks each file and lists it, so the path we exec is the
///   binary itself.
/// - The std facts directory is read-only and **not** per file: it holds
///   every standard package's facts (megabytes), materialized once in the
///   shared stage and linked in as one subtree; the unit opens the files it
///   needs by path ([`staged_std_facts_path`]).
/// - Everything else is copied in.
pub(super) fn unit_dep_shape(group: &str) -> DepShape {
    match group {
        GOVET_TOOL_GROUP => DepShape::staged(&[
            hplugin::driver::input_facts::READ_ONLY_ANNOTATION,
            hplugin::driver::input_facts::STAGE_PER_FILE_ANNOTATION,
        ]),
        STD_FACTS_GROUP => DepShape::staged(&[hplugin::driver::input_facts::READ_ONLY_ANNOTATION]),
        _ => DepShape::staged(&[]),
    }
}

/// The analysis facts of one import (or of the whole standard library) failed
/// or cannot be used. It names the import and the target that produces its
/// facts, a `_lint-facts`, an `_lint-analyze` or the std facts target, so the
/// user knows what to pass to `heph inspect failure`. Both come typed from the
/// def and the staged inputs, never from a message.
#[derive(Debug)]
pub(crate) struct ImportFactsError {
    /// The import path; `None` for the standard library's one facts target.
    pub(crate) import_path: Option<String>,
    /// The producing target's address. `None` when nothing of its dep group
    /// was staged, so no input names it.
    pub(crate) facts_target: Option<String>,
    pub(crate) problem: ImportFactsProblem,
}

#[derive(Debug)]
pub(crate) enum ImportFactsProblem {
    /// Computing them failed: the facts target's own run, as the context of
    /// its cause (heph-govet's exit).
    RunFailed,
    /// The facts dep staged `staged`, which is not a facts file.
    NotAFactsFile { staged: String },
    /// The std facts target wrote no facts for the import.
    NoStdFacts,
}

impl std::fmt::Display for ImportFactsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let import = match &self.import_path {
            Some(ip) => format!("import {ip}"),
            None => "the standard library".to_string(),
        };
        let target = self.facts_target.as_deref().unwrap_or("its facts target");
        match &self.problem {
            ImportFactsProblem::RunFailed => write!(
                f,
                "computing the analysis facts of {import}, which linting a package that \
                 imports it reads (see heph inspect failure {target})"
            ),
            ImportFactsProblem::NotAFactsFile { staged } => write!(
                f,
                "the analysis facts of {import}, from {target}, are {staged}, not a \
                 {LINT_FACTS}: the facts dep must select that target's `facts` output group"
            ),
            ImportFactsProblem::NoStdFacts => write!(
                f,
                "no analysis facts for {import}: {target} wrote none for it, or was not staged"
            ),
        }
    }
}

impl std::error::Error for ImportFactsError {}

/// [`UnitImports`] for `import_paths`, from the `lib_*` and `facts_*` dep
/// groups of `deps`, and for `std_facts_imports` from the staged std facts
/// directory.
pub(super) fn unit_imports(
    req: &ManagedRunRequest<'_, '_>,
    deps: &DepGroups,
    import_paths: &[String],
    std_facts_imports: &[String],
) -> anyhow::Result<UnitImports> {
    let mut package_file: BTreeMap<String, String> = BTreeMap::new();
    let mut import_map: BTreeMap<String, String> = BTreeMap::new();
    let mut package_vetx: BTreeMap<String, String> = BTreeMap::new();
    for ip in import_paths {
        import_map.insert(ip.clone(), ip.clone());

        // unitchecker (x/tools ≥ v0.50) reads an import's types from its facts
        // (vetx) file, so an import with a facts group has no archive (see
        // `unit_deps`).
        let facts_group = import_path_to_facts_group(ip);
        if deps.origins(&facts_group).next().is_some() {
            let facts = single_staged_path(req, deps, &facts_group)
                .with_context(|| format!("locate the staged analysis facts of import {ip}"))?;
            // unitchecker gob-decodes whatever this points at, so a wrong file
            // surfaces as a cryptic "decoding facts: unexpected EOF". The dep
            // selects `|facts`, so the only staged file is the facts one — assert
            // it rather than trust it.
            if !facts.ends_with(LINT_FACTS) {
                return Err(ImportFactsError {
                    import_path: Some(ip.clone()),
                    facts_target: deps.producer(req, &facts_group),
                    problem: ImportFactsProblem::NotAFactsFile { staged: facts },
                }
                .into());
            }
            package_vetx.insert(ip.clone(), facts);
            continue;
        }

        // The rest read an archive: a standard import, whose facts come from
        // the std facts directory below, and a test lib of a config-less module,
        // which has no facts (see `ProviderInner::lint_facts_addr`). For that one
        // heph-govet builds a types-only, no-facts vetx file from the archive
        // (tools/heph-govet/vetx.go), and analyzers degrade to intra-package for
        // that one dependency only.
        let lib_group = import_path_to_dep_group(ip);
        let archive = single_staged_path(req, deps, &lib_group)
            .with_context(|| format!("locate staged archive for lib {ip}"))?;
        package_file.insert(ip.clone(), archive);
    }
    for ip in std_facts_imports {
        let facts = staged_std_facts_path(&req.sandbox_ws_dir, ip);
        if !facts.is_file() {
            return Err(ImportFactsError {
                import_path: Some(ip.clone()),
                facts_target: deps.producer(req, STD_FACTS_GROUP),
                problem: ImportFactsProblem::NoStdFacts,
            }
            .into());
        }
        package_vetx.insert(ip.clone(), facts.to_string_lossy().into_owned());
    }

    // `unsafe` is a pseudo-package: it has no archive, so `go list` never reports
    // it as a lib and it has no `lib_*` dep group. unitchecker still resolves it
    // through ImportMap like any other import (the gc importer then returns
    // `types.Unsafe` without opening a file), so a package importing `unsafe`
    // fails with `can't resolve import ""` unless the map carries it.
    import_map.insert("unsafe".to_string(), "unsafe".to_string());
    Ok(UnitImports {
        package_file,
        import_map,
        package_vetx,
    })
}

/// [`DepGroups::single_staged_path`] for a one-output group (lib archive,
/// facts, tool), rejecting a directory: read-only staging lists only a subtree *root* unless the
/// input opts into per-file staging, and handing that directory to `exec` fails
/// as a bare `Permission denied` far from the cause. Fail with the reason here.
pub(super) fn single_staged_path(
    req: &ManagedRunRequest<'_, '_>,
    deps: &DepGroups,
    group: &str,
) -> anyhow::Result<String> {
    let path = deps.single_staged_path(req, group)?;
    anyhow::ensure!(
        !std::path::Path::new(&path).is_dir(),
        "staged path for dep group {group} is a directory ({path}), not a file — the input \
         must opt into per-file staging (STAGE_PER_FILE_ANNOTATION) for its files to be listed"
    );
    Ok(path)
}

/// Run `heph-govet`, returning captured stdout (the report). A non-zero exit
/// means the tool itself failed (bad cfg, type-check error, an analyzer
/// error, a refused config) — findings do NOT fail here: heph-govet exits 0
/// for those.
pub(super) async fn exec_govet(
    govet_bin: &std::path::Path,
    args: Vec<OsString>,
    env: &HashMap<String, String>,
    cwd: &std::path::Path,
    log: &mut ToolLog<'_>,
    runner: hexecrunner::RunnerRef<'_>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<Vec<u8>> {
    let output = run_captured(
        govet_bin,
        args,
        env,
        cwd,
        ProcessGroup::Inherit,
        runner,
        ctoken,
    )
    .await
    .context("wait for heph-govet")?;
    if !output.status.success() {
        // The tool's output goes to the target's log, whose tail the
        // failure box renders, rather than into the message.
        return Err(log.failed(&output).await.context("heph-govet failed"));
    }
    // stdout is the report — the target's `lint-report.json`, which
    // `go_lint_gate` keys on — so it is data and never the log.
    log.write(&output, Streams::STDERR).await;
    Ok(output.stdout)
}

// ---------------------------------------------------------------------------
// Gate driver: fails the build when a package's lint report has findings.
//
// `go_lint` (the analyze target, `_lint-analyze`) always exits 0 so facts are produced
// and cached even for a package with findings — otherwise dependents could not
// build their own facts. `go_lint_gate` (the user-facing `lint` target) consumes
// the analyze target's `report` output and is the thing that actually fails:
// cheap, cache-keyed on the report bytes, separate from fact production.
// ---------------------------------------------------------------------------

pub struct GoLintGateDriver;

impl GoLintGateDriver {
    pub fn new() -> Self {
        Self
    }
}

impl Default for GoLintGateDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Spec)]
struct GoLintGateSpec {
    /// Dependencies, grouped by name → list of target addresses. The `report`
    /// group carries the analyze target's `lint-report.json` output.
    deps: HashMap<String, Vec<String>>,
    /// Per `report` dep, in order: the build (GOOS/GOARCH/tags variant) it was
    /// analyzed under. A plain report is paired with the test reports of its
    /// own build (spec A3). Empty: every report is of one build.
    report_builds: Vec<String>,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

/// The gate's key is its format version, its `report_builds` and its inputs;
/// `deps` stays off the def hash as everywhere: see [`DepGroups`].
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct GoLintGateDef {
    #[serde(default)]
    deps: DepGroups,
    #[serde(default)]
    report_builds: Vec<String>,
}

/// 2: reads report v2 (attribution from the report, caps, A3 variants).
const GO_LINT_GATE_FORMAT_VERSION: u32 = 2;

// ---------------------------------------------------------------------------
// The lint report (v2), as heph-govet writes it (tools/heph-govet/report.go):
//
//   {"heph:meta": {"report": 2, "variant": "plain", "run_tests": true,
//                  "max_issues_per_linter": 50, "max_same_issues": 3},
//    "<package ID>": {"<linter>": [{"linter": "gosec", "posn": "p/a.go:10:7",
//                                   "file": "p/a.go", "line": 10, "column": 7,
//                                   "message": "…", "suggested_fixes": [{"edits":
//                                   [{"filename", "start", "end", "new"}]}],
//                                   "fix_only": true}]}}
//
// `fix_only` (absent = false) marks a finding only golangci-lint's per-file
// formatter cap drops: the fixer applies it, the gate never shows it (D26).
//
// heph-govet is the only code that knows golangci-lint: it attributes each
// finding to its linter (I6) and hands the gate the config's caps and
// `run.tests` through `heph:meta`, so nothing here parses YAML (D6).
// ---------------------------------------------------------------------------

/// The report version the gate and fixer read (`heph:meta.report`). An unmarked
/// report counts as 1. A bump is only for a change to the meaning of findings
/// or edits (A16).
const REPORT_VERSION: u64 = 2;

/// The report's metadata key. A colon cannot appear in an import path, so it
/// never collides with a package entry.
const REPORT_META_KEY: &str = "heph:meta";

/// The second half of every "this report is not one I read" error: the cause
/// is always a heph-govet that does not match this heph.
const REPORT_MISMATCH: &str = "the heph-govet that wrote it does not match this heph \
     (heph-govet and the Go plugin come from one heph release; rebuild heph-govet from it)";

/// golangci-lint v2.14.0's `run.go` when go.mod has no `go` directive
/// (`pkg/config`'s `defaultGoVersion`).
pub const GOLANGCI_DEFAULT_GO_VERSION: &str = "1.22";

/// The analyze target of a package's own files (and the facts its dependents read).
pub const ANALYZE_TARGET: &str = "_lint-analyze";
/// The analyze target of a package with its in-package `_test.go` files.
pub const ANALYZE_TEST_TARGET: &str = "_lint-analyze-test";
/// The analyze target of a package's external `_test` package.
pub const ANALYZE_XTEST_TARGET: &str = "_lint-analyze-xtest";

/// Which unit of a package an analyze target lints: golangci-lint's view of a
/// package under `run.tests` (spec A3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LintVariant {
    /// The package's own files.
    Plain,
    /// The package with its in-package `_test.go` files (`p [p.test]`).
    Test,
    /// The package's external `_test` package (`p_test [p.test]`).
    Xtest,
}

impl LintVariant {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Test => "test",
            Self::Xtest => "xtest",
        }
    }

    /// The name of the analyze target that lints this unit of a package.
    pub fn analyze_target_name(self) -> &'static str {
        match self {
            Self::Plain => ANALYZE_TARGET,
            Self::Test => ANALYZE_TEST_TARGET,
            Self::Xtest => ANALYZE_XTEST_TARGET,
        }
    }

    /// The variant an analyze target name lints, if it names one.
    pub fn from_analyze_target_name(name: &str) -> Option<Self> {
        match name {
            ANALYZE_TARGET => Some(Self::Plain),
            ANALYZE_TEST_TARGET => Some(Self::Test),
            ANALYZE_XTEST_TARGET => Some(Self::Xtest),
            _ => None,
        }
    }

    /// The spec's `variant` string; empty is `plain`.
    fn parse(s: &str) -> anyhow::Result<Self> {
        match s {
            "" | "plain" => Ok(Self::Plain),
            "test" => Ok(Self::Test),
            "xtest" => Ok(Self::Xtest),
            other => anyhow::bail!("go_lint: variant {other:?}: want plain, test or xtest"),
        }
    }
}

/// `heph:meta`, less the version (checked before this is decoded). Unknown
/// keys are ignored: later layers add records here without a version bump.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct ReportMeta {
    variant: LintVariant,
    /// golangci-lint's `run.tests`.
    run_tests: bool,
    /// `issues.max-issues-per-linter`; 0 or less is no limit.
    max_issues_per_linter: i64,
    /// `issues.max-same-issues`; 0 or less is no limit.
    max_same_issues: i64,
    /// What golangci-lint's processors dropped, by reason (A16/A17). Display
    /// only: never part of pass/fail or of the fixer's edits. Absent in a
    /// report with nothing suppressed; a reason this heph does not know is
    /// kept and printed as is (a new reason is not a version bump).
    #[serde(default)]
    suppressed: BTreeMap<String, Suppressed>,
}

/// The findings one reason suppressed: `count` in all, `sample` the first of
/// them in a stable order, `omitted` the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(super) struct Suppressed {
    pub(super) count: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) omitted: u64,
    #[serde(default)]
    pub(super) sample: Vec<SuppressedRecord>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One suppression record. A per-finding record names the finding
/// (`linter`, `posn`, `message`); a per-file one (`generated`,
/// `path_exclusion`) its `file` and `count`. `by` is the directive, rule or
/// pattern that suppressed it, `at` where that is written (config:line or
/// file:line). Every field is optional, so a record of a reason this heph does
/// not know still decodes.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(super) struct SuppressedRecord {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) linter: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) posn: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) file: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) count: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) by: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) at: String,
}

/// One finding. `linter` is the golangci-lint linter that found it, the name a
/// `//nolint:` directive takes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct ReportFinding {
    linter: String,
    posn: String,
    file: String,
    line: u64,
    #[serde(default)]
    column: u64,
    message: String,
    #[serde(default)]
    suggested_fixes: Vec<ReportFix>,
    /// A finding golangci-lint's `max_per_file_from_linter` drops (one per file
    /// from each formatter linter): the gate skips it, the fixer applies it, as
    /// `golangci-lint run --fix` lifts that cap (D26).
    #[serde(default)]
    fix_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct ReportFix {
    #[serde(default)]
    edits: Vec<ReportEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct ReportEdit {
    filename: String,
    start: usize,
    end: usize,
    #[serde(default)]
    new: String,
}

#[derive(Debug)]
struct LintReport {
    meta: ReportMeta,
    findings: Vec<ReportFinding>,
}

/// Parse a v2 lint report. A report with no `heph:meta` marker, or a version
/// other than [`REPORT_VERSION`], is refused, naming the heph-govet mismatch;
/// nothing is guessed (A2). So is an absolute path: heph-govet writes every
/// path workspace-relative (`-heph-root`), and an absolute one would name a
/// sandbox that no longer exists when the gate prints it (A16).
fn parse_report(json: &[u8]) -> anyhow::Result<LintReport> {
    let mut root: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(json).context("parse the lint report as a JSON object")?;
    let Some(meta) = root.remove(REPORT_META_KEY) else {
        anyhow::bail!(
            "the lint report has no {REPORT_META_KEY:?} marker, so it is report v1, and this \
             heph reads v{REPORT_VERSION}: {REPORT_MISMATCH}"
        );
    };
    match meta.get("report").and_then(serde_json::Value::as_u64) {
        Some(REPORT_VERSION) => {}
        Some(v) => anyhow::bail!(
            "the lint report is v{v}, and this heph reads v{REPORT_VERSION}: {REPORT_MISMATCH}"
        ),
        None => anyhow::bail!(
            "the lint report's {REPORT_META_KEY:?} has no report version: {REPORT_MISMATCH}"
        ),
    }
    let meta: ReportMeta = serde_json::from_value(meta)
        .with_context(|| format!("decode the lint report's {REPORT_META_KEY:?}"))?;

    let mut findings = Vec::new();
    for (pkg, by_linter) in root {
        let by_linter: BTreeMap<String, Vec<ReportFinding>> = serde_json::from_value(by_linter)
            .with_context(|| format!("decode the lint report's findings for {pkg}"))?;
        for f in by_linter.into_values().flatten() {
            ensure_relative(&f.file)?;
            ensure_relative(&f.posn)?;
            for e in f.suggested_fixes.iter().flat_map(|fix| &fix.edits) {
                ensure_relative(&e.filename)?;
            }
            findings.push(f);
        }
    }
    Ok(LintReport { meta, findings })
}

fn ensure_relative(path: &str) -> anyhow::Result<()> {
    let path_ref = std::path::Path::new(path);
    anyhow::ensure!(
        !path_ref.is_absolute(),
        "the lint report names an absolute path, {path}: heph-govet writes every path \
         relative to the workspace (-heph-root), so {REPORT_MISMATCH}"
    );
    // heph-govet fails the analysis on a finding outside the workspace (D29),
    // so a `..` here would only have the fixer write outside it.
    anyhow::ensure!(
        !path_ref
            .components()
            .any(|c| c == std::path::Component::ParentDir),
        "the lint report names a path outside the workspace, {path}: heph-govet writes \
         every path inside the workspace (-heph-root), so {REPORT_MISMATCH}"
    );
    Ok(())
}

/// A report a consumer staged, with the build its analyze target ran under.
#[derive(Debug)]
struct StagedReport {
    build: String,
    report: LintReport,
}

/// The reports golangci-lint would lint, and the caps their config sets.
#[derive(Debug)]
pub(super) struct SelectedReports {
    reports: Vec<LintReport>,
    /// The build each of `reports` ran under, by index.
    builds: Vec<String>,
    max_issues_per_linter: i64,
    max_same_issues: i64,
}

/// Keep the reports golangci-lint would have produced (spec A3).
///
/// golangci-lint drops a package's plain variant when it loads the package's
/// test variant (`p [p.test]`, lint/package.go `filterDuplicatePackages`), so
/// that a helper used only from a `_test.go` file is not `unused`. Its xtest
/// (`p_test [p.test]`) is another package and drops nothing. So:
///
/// - `run.tests` true: a plain report is discarded when its build has a `test`
///   report. A build with no test variant keeps its plain report.
/// - `run.tests` false: only the plain reports are kept.
///
/// Every report comes from one `.golangci.yml`, so they agree on `run.tests` and
/// the caps; reports that disagree are refused rather than reconciled.
fn select_reports(staged: Vec<StagedReport>) -> anyhow::Result<SelectedReports> {
    let Some(first) = staged.first() else {
        anyhow::bail!("no lint report to select from");
    };
    let meta = first.report.meta.clone();
    for s in &staged {
        let m = &s.report.meta;
        anyhow::ensure!(
            (m.run_tests, m.max_issues_per_linter, m.max_same_issues)
                == (
                    meta.run_tests,
                    meta.max_issues_per_linter,
                    meta.max_same_issues
                ),
            "the lint reports of one package disagree on run.tests or the issue caps \
             ({:?} vs {:?}), though they come from one config: {REPORT_MISMATCH}",
            meta,
            m,
        );
    }
    let builds_with_test: std::collections::HashSet<String> = staged
        .iter()
        .filter(|s| s.report.meta.variant == LintVariant::Test)
        .map(|s| s.build.clone())
        .collect();
    let (reports, builds) = staged
        .into_iter()
        .filter(|s| match (meta.run_tests, s.report.meta.variant) {
            (true, LintVariant::Plain) => !builds_with_test.contains(&s.build),
            (true, LintVariant::Test | LintVariant::Xtest) => true,
            (false, variant) => variant == LintVariant::Plain,
        })
        .map(|s| (s.report, s.build))
        .unzip();
    Ok(SelectedReports {
        reports,
        builds,
        max_issues_per_linter: meta.max_issues_per_linter,
        max_same_issues: meta.max_same_issues,
    })
}

/// What the gate prints: every finding of the selected reports, and the lines
/// golangci-lint's issue caps hide from the message.
#[derive(Debug, PartialEq, Eq)]
struct GateFindings {
    /// Every finding, uncapped: pass/fail depends on this alone (D13).
    total: usize,
    /// The findings the message lists, `posn: message (linter)`, sorted.
    shown: Vec<String>,
    /// One line per cap that hid something.
    hidden: Vec<String>,
    /// The findings the selected reports' processors suppressed, every reason
    /// summed (A18). The discarded plain variant's records are not counted:
    /// they went with its report (A3).
    suppressed: u64,
}

impl GateFindings {
    /// The gate's failure message, or `None` when there is nothing to report.
    /// When something was suppressed, it ends with the count and the command
    /// that prints package `pkg`'s `lint-inspect` text, which lists them
    /// (A18).
    fn message(&self, pkg: &str) -> Option<String> {
        if self.total == 0 {
            return None;
        }
        let mut msg = format!("lint found {} issue(s):", self.total);
        for line in self.shown.iter().chain(&self.hidden) {
            msg.push('\n');
            msg.push_str(line);
        }
        if self.suppressed > 0 {
            let findings = if self.suppressed == 1 {
                "finding"
            } else {
                "findings"
            };
            msg.push_str(&format!(
                "\n{} {findings} suppressed; run `heph run //{pkg}:{LINT_INSPECT_TARGET} \
                 --cat-out --output {LINT_INSPECT_TEXT_GROUP}` for why",
                self.suppressed
            ));
        }
        Some(msg)
    }
}

/// The suppressed findings of the selected reports, every reason summed, as
/// [`merged_suppressed`] counts them: the number `lint-inspect` prints.
fn suppressed_total(selected: &SelectedReports) -> u64 {
    merged_suppressed(selected, 0)
        .values()
        .map(|s| s.count)
        .sum()
}

/// The selected reports' suppression records merged by reason: samples
/// concatenated, sorted and deduplicated (one finding seen by two units is one
/// record), then cut to `cap` with the rest counted as omitted.
///
/// A file every build compiles is suppressed in each build's report, as its
/// findings are before the gate's dedupe, so a reason's count is not the sum
/// of its reports': it is the larger of its busiest build's count (that
/// build's units summed) and its distinct records'. A suppression every build
/// sees counts once. The count is exact when every report's sample is whole,
/// and otherwise a lower bound: a record a report omitted cannot be told
/// apart from another build's.
pub(super) fn merged_suppressed(
    selected: &SelectedReports,
    cap: usize,
) -> BTreeMap<String, Suppressed> {
    let mut out: BTreeMap<String, Suppressed> = BTreeMap::new();
    let mut per_build: BTreeMap<(&str, &str), u64> = BTreeMap::new();
    for (report, build) in selected.reports.iter().zip(&selected.builds) {
        for (reason, s) in &report.meta.suppressed {
            *per_build.entry((reason, build)).or_default() += s.count;
            out.entry(reason.clone())
                .or_default()
                .sample
                .extend(s.sample.iter().cloned());
        }
    }
    for ((reason, _), n) in per_build {
        if let Some(m) = out.get_mut(reason) {
            m.count = m.count.max(n);
        }
    }
    for m in out.values_mut() {
        let key = |r: &SuppressedRecord| {
            (
                r.file.clone(),
                r.posn.clone(),
                r.linter.clone(),
                r.message.clone(),
                r.by.clone(),
                r.at.clone(),
                r.count,
            )
        };
        m.sample.sort_by_key(key);
        m.sample.dedup();
        let distinct: u64 = m.sample.iter().map(|r| r.count.max(1)).sum();
        m.count = m.count.max(distinct);
        m.sample.truncate(cap);
        let shown: u64 = m.sample.iter().map(|r| r.count.max(1)).sum();
        m.omitted = m.count.saturating_sub(shown);
    }
    out
}

/// Union the selected reports' findings and apply golangci-lint's issue caps to
/// what the message shows (D13).
///
/// A finding in any report fails the gate. A file every build variant compiles
/// yields the same finding in each, so identical findings collapse. The order is
/// a deterministic sort (file, line, column, linter, message), so the message
/// does not depend on staging order, and the caps then apply in golangci-lint's
/// processor order: `max-same-issues` (same message text), then
/// `max-issues-per-linter`. A limit of 0 or less is no limit. Caps only shorten
/// the message: `total` counts every finding.
fn gate_findings(selected: &SelectedReports) -> GateFindings {
    let mut findings: Vec<&ReportFinding> = selected
        .reports
        .iter()
        .flat_map(|r| &r.findings)
        .filter(|f| !f.fix_only)
        .collect();
    fn key(f: &ReportFinding) -> (&str, u64, u64, &str, &str) {
        (&f.file, f.line, f.column, &f.linter, &f.message)
    }
    findings.sort_by(|a, b| key(a).cmp(&key(b)));
    findings.dedup_by(|a, b| key(a) == key(b));

    let over = |count: usize, limit: i64| {
        usize::try_from(limit)
            .ok()
            .is_some_and(|limit| limit > 0 && count > limit)
    };
    let mut same: HashMap<&str, usize> = HashMap::new();
    let mut per_linter: HashMap<&str, usize> = HashMap::new();
    let (mut hidden_same, mut hidden_linter) = (0usize, 0usize);
    let mut shown = Vec::new();
    for f in &findings {
        let n = same.entry(f.message.as_str()).or_default();
        *n += 1;
        if over(*n, selected.max_same_issues) {
            hidden_same += 1;
            continue;
        }
        let n = per_linter.entry(f.linter.as_str()).or_default();
        *n += 1;
        if over(*n, selected.max_issues_per_linter) {
            hidden_linter += 1;
            continue;
        }
        shown.push(format!("{}: {} ({})", f.posn, f.message, f.linter));
    }
    let mut hidden = Vec::new();
    if hidden_same > 0 {
        hidden.push(format!(
            "{hidden_same} more hidden by max-same-issues: {}",
            selected.max_same_issues
        ));
    }
    if hidden_linter > 0 {
        hidden.push(format!(
            "{hidden_linter} more hidden by max-issues-per-linter: {}",
            selected.max_issues_per_linter
        ));
    }
    GateFindings {
        total: findings.len(),
        shown,
        hidden,
        suppressed: suppressed_total(selected),
    }
}

/// The `report_builds` of a gate or fixer spec, checked against its `report`
/// deps: one build per report, or none at all (every report of one build).
pub(super) fn report_builds(
    deps: &HashMap<String, Vec<String>>,
    builds: Vec<String>,
    driver: &str,
) -> anyhow::Result<Vec<String>> {
    let reports = deps.get("report").map_or(0, Vec::len);
    anyhow::ensure!(
        builds.is_empty() || builds.len() == reports,
        "{driver}: report_builds names {} build(s) for {reports} report dep(s)",
        builds.len(),
    );
    Ok(builds)
}

/// The def hash of a report consumer (the gate or the fixer): its format
/// version, and its `report_builds`, whose pairing of reports to builds decides
/// which reports count (A3).
fn report_consumer_hash(
    driver: &str,
    addr: &Addr,
    format_version: u32,
    report_builds: &[String],
) -> Vec<u8> {
    def_hash(driver, addr, &(format_version, report_builds))
}

#[async_trait]
impl ManagedDriver for GoLintGateDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "lint_gate".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        GoLintGateSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let pkg = req.target_spec.addr.package.clone();
        let spec = GoLintGateSpec::from(&req.target_spec.config).context("parse go_lint_gate")?;

        let (inputs, deps) = report_consumer_inputs(&spec.deps, &pkg)?;
        let report_builds = report_builds(&spec.deps, spec.report_builds, "go_lint_gate")?;

        let hash = report_consumer_hash(
            "go_lint_gate",
            &req.target_spec.addr,
            GO_LINT_GATE_FORMAT_VERSION,
            &report_builds,
        );

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(GoLintGateDef {
                    deps,
                    report_builds,
                }),
                inputs,
                cache: CacheConfig::on(true),
                hash,
                resources: spec.resources,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        // One staged report per analyze unit (the `report` deps). The gate
        // is the union of the ones golangci-lint would lint: a finding in any
        // fails. See `gate_findings` for the dedupe, the order and the caps.
        let def = req.request.target.def_de::<GoLintGateDef>();
        let selected = read_reports(&def.deps, &def.report_builds, &req, "go_lint_gate")?;
        let pkg = req.request.target.addr.package.as_str();
        if let Some(msg) = gate_findings(&selected).message(pkg) {
            anyhow::bail!("{msg}");
        }
        Ok(ManagedRunResponse::default())
    }
}

// ---------------------------------------------------------------------------
// Fix driver: applies go/analysis suggested fixes back into source (codegen).
//
// `_lint-analyze`'s `-json` report already carries each diagnostic's `suggested_fixes`
// (byte-offset text edits). `go_lint_fix` (the user-facing `lint` target)
// consumes that report plus the package's own `.go` sources, applies the edits,
// and declares the rewritten sources as `codegen=in_place` outputs — so the
// engine writes them back over the tracked source files. Purely mechanical: no
// re-analysis, and it reuses `_lint-analyze`'s cache.
// ---------------------------------------------------------------------------

/// A single suggested-fix text edit: replace bytes `[start, end)` of `file`
/// (basename) with `new`. `start`/`end` are 0-based byte offsets into the file
/// as the analyzer parsed it; `_lint-analyze` and `lint` stage byte-identical
/// sources, so the offsets line up.
#[derive(Debug)]
struct FixEdit {
    start: usize,
    end: usize,
    new: String,
}

/// A report's edits grouped by source-file basename. Only the FIRST suggested
/// fix of each finding is taken — extra fixes are alternatives, not additional
/// edits (the go/analysis convention an auto-fixer follows). Findings without a
/// suggested fix contribute nothing. Uncapped: the caps shorten only the
/// gate's message (D13).
///
/// Files are keyed by basename because the report's `filename` is
/// workspace-relative; a package's Go files are flat (one directory), so
/// basenames are unique within it.
fn report_edits(report: &LintReport) -> HashMap<String, Vec<FixEdit>> {
    let mut out: HashMap<String, Vec<FixEdit>> = HashMap::new();
    let first_fixes = report
        .findings
        .iter()
        .filter_map(|f| f.suggested_fixes.first());
    for e in first_fixes.flat_map(|fix| &fix.edits) {
        if e.filename.is_empty() || e.end < e.start {
            continue;
        }
        let base = std::path::Path::new(&e.filename)
            .file_name()
            .map_or_else(|| e.filename.clone(), |s| s.to_string_lossy().into_owned());
        out.entry(base).or_default().push(FixEdit {
            start: e.start,
            end: e.end,
            new: e.new.clone(),
        });
    }
    out
}

/// Merge the per-variant reports into one edit set per source file.
///
/// Within a single report, overlapping edits are left alone — [`apply_edits`]
/// resolves those with go/analysis' own earliest-wins rule. *Across* reports the
/// situation is different: a file every variant compiles produces the same
/// diagnostic in each, so byte-identical edits are deduped; but two variants
/// proposing *different* rewrites of the same bytes is a genuine ambiguity with
/// no basis to prefer either, so it fails rather than silently applying whichever
/// report happened to be staged first.
fn merge_report_edits(reports: &[LintReport]) -> anyhow::Result<HashMap<String, Vec<FixEdit>>> {
    /// Same span, same replacement — the same diagnostic seen by another variant.
    fn is_same(a: &FixEdit, b: &FixEdit) -> bool {
        a.start == b.start && a.end == b.end && a.new == b.new
    }
    /// Spans that can't both be applied: they overlap, or they are the same span
    /// (which covers two insertions at one offset, where `start == end` makes the
    /// overlap test vacuous).
    fn collides(a: &FixEdit, b: &FixEdit) -> bool {
        (a.start < b.end && b.start < a.end) || (a.start == b.start && a.end == b.end)
    }

    let mut out: HashMap<String, Vec<FixEdit>> = HashMap::new();
    for report in reports {
        for (file, edits) in report_edits(report) {
            let merged = out.entry(file.clone()).or_default();
            // Only edits contributed by *earlier* reports are compared against;
            // this report's own overlaps stay for `apply_edits` to arbitrate.
            let prior = merged.len();
            for e in edits {
                // `take(prior)` rather than `merged[..prior]`: same elements,
                // no panicking slice index.
                if merged.iter().take(prior).any(|x| is_same(x, &e)) {
                    continue;
                }
                if let Some((start, end, new)) = merged
                    .iter()
                    .take(prior)
                    .find(|x| collides(x, &e))
                    .map(|x| (x.start, x.end, x.new.clone()))
                {
                    anyhow::bail!(
                        "go_lint_fix: build variants disagree on how to fix {file}: \
                         bytes [{start}, {end}) → {new:?} vs bytes [{}, {}) → {:?}. \
                         Nothing can pick a winner — fix the diagnostic by hand, or \
                         narrow the variant set the package is linted under.",
                        e.start,
                        e.end,
                        e.new,
                    );
                }
                merged.push(e);
            }
        }
    }
    Ok(out)
}

/// Apply `edits` to `src`, returning the rewritten bytes, or `None` when nothing
/// applies. Edits are sorted by start offset; any that fall out of range or
/// overlap an already-accepted edit are dropped (keeping the earliest — the same
/// conflict rule go/analysis' own fix applier uses). The accepted, non-
/// overlapping edits are then spliced in a single left-to-right pass.
fn apply_edits(src: &[u8], edits: &mut [FixEdit]) -> Option<Vec<u8>> {
    if edits.is_empty() {
        return None;
    }
    edits.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    let mut accepted: Vec<&FixEdit> = Vec::with_capacity(edits.len());
    let mut last_end = 0usize;
    for e in edits.iter() {
        if e.start > e.end || e.end > src.len() {
            continue;
        }
        // Overlaps the previously accepted edit → drop (earliest wins).
        if !accepted.is_empty() && e.start < last_end {
            continue;
        }
        accepted.push(e);
        last_end = e.end;
    }
    if accepted.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(src.len());
    let mut cursor = 0usize;
    for e in accepted {
        out.extend_from_slice(src.get(cursor..e.start).unwrap_or_default());
        out.extend_from_slice(e.new.as_bytes());
        cursor = e.end;
    }
    out.extend_from_slice(src.get(cursor..).unwrap_or_default());
    Some(out)
}

pub struct GoLintFixDriver;

impl GoLintFixDriver {
    pub fn new() -> Self {
        Self
    }
}

impl Default for GoLintFixDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Spec)]
struct GoLintFixSpec {
    /// Dependencies, grouped by name → list of target addresses. The `report`
    /// group carries the analyze target's `lint-report.json`; the default (`""`)
    /// group the package `.go` sources rewritten in place.
    deps: HashMap<String, Vec<String>>,
    /// Declared outputs, grouped by name → list of package-relative paths (the
    /// `.go` files, written back in place).
    out: HashMap<String, Vec<String>>,
    /// Per `report` dep, its build: as [`GoLintGateSpec`]'s `report_builds`.
    report_builds: Vec<String>,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

/// Hashed like [`GoLintGateDef`].
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct GoLintFixDef {
    #[serde(default)]
    deps: DepGroups,
    #[serde(default)]
    report_builds: Vec<String>,
}

/// 2: reads report v2, and fixes from the reports the gate keeps (A3).
const GO_LINT_FIX_FORMAT_VERSION: u32 = 2;

#[async_trait]
impl ManagedDriver for GoLintFixDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "lint_fix".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        GoLintFixSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let pkg = req.target_spec.addr.package.clone();
        let spec = GoLintFixSpec::from(&req.target_spec.config).context("parse go_lint_fix")?;

        let (inputs, deps) = report_consumer_inputs(&spec.deps, &pkg)?;

        // The rewritten `.go` files are `codegen=in_place` outputs: the engine
        // writes them back over the tracked source files after a top-level run.
        let outputs = pkg_outputs(
            pkg.as_str(),
            &spec.out,
            &CodegenMode::InPlace {
                write_on_failure: true,
            },
        );

        let report_builds = report_builds(&spec.deps, spec.report_builds, "go_lint_fix")?;
        let hash = report_consumer_hash(
            "go_lint_fix",
            &req.target_spec.addr,
            GO_LINT_FIX_FORMAT_VERSION,
            &report_builds,
        );

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(GoLintFixDef {
                    deps,
                    report_builds,
                }),
                inputs,
                outputs,
                cache: CacheConfig::on(true),
                hash,
                resources: spec.resources,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        // One report per analyze unit (the `report` deps); the ones the gate keeps
        // are merged into a single edit set per file — see `merge_report_edits`.
        let def = req.request.target.def_de::<GoLintFixDef>();
        let selected = read_reports(&def.deps, &def.report_builds, &req, "go_lint_fix")?;
        let mut edits_by_file = merge_report_edits(&selected.reports)?;

        // Apply the edits to each staged source, rewriting it in place. The
        // default (`""`) group is staged as a plain writable copy (not read-only,
        // so not hardlinked to a cache blob), so an in-place overwrite is safe.
        for src in def.deps.staged_paths(&req, "")? {
            let base = std::path::Path::new(&src)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned());
            let Some(mut edits) = base.and_then(|b| edits_by_file.remove(&b)) else {
                continue;
            };
            let orig = std::fs::read(&src).with_context(|| format!("read source for fix {src}"))?;
            if let Some(fixed) = apply_edits(&orig, &mut edits)
                && fixed != orig
            {
                std::fs::write(&src, &fixed)
                    .with_context(|| format!("write fixed source {src}"))?;
            }
        }

        Ok(ManagedRunResponse::default())
    }
}

// ---------------------------------------------------------------------------
// Provider-facing spec builder
// ---------------------------------------------------------------------------

use crate::plugingo::addr_util::{LibUse, import_path_to_dep_group, lib_dep_ref};
use crate::plugingo::factors::Factors;
use crate::plugingo::listed;
use crate::plugingo::pkg_analysis::GoModule;
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hplugin::provider::TargetSpec;
use std::collections::BTreeSet;

/// Parameters for [`build_lint_spec`].
pub struct LintParams<'a> {
    pub addr: Addr,
    /// Import path of the package under analysis.
    pub import_path: &'a str,
    /// Path of the module the package belongs to (cfg `ModulePath`, A9).
    pub module_path: &'a str,
    /// The module root's workspace-relative directory (`""` at the workspace
    /// root): heph-govet's working directory.
    pub module_dir: &'a str,
    /// Which unit of the package this target lints (A3).
    pub variant: LintVariant,
    pub factors: &'a Factors,
    pub go_version: &'a str,
    /// The package's module; its `go` line is the cfg `GoVersion`.
    pub module: Option<&'a GoModule>,
    /// golangci-lint's `run.go` for the module.
    pub run_go: Option<&'a str>,
    /// `(import_path, build_lib archive addr)` of every import; the archive is
    /// a dep only of one with no facts target of its own (see `unit_deps`).
    pub transitive_libs: &'a [(String, Addr)],
    /// `(import_path, facts target addr)` — `facts_*` dep groups; the deps whose
    /// types and facts feed the analysis. Subset of `transitive_libs`.
    pub facts_libs: &'a [(String, Addr)],
    /// Compile sources (`.go`) → the default (`""`) dep group.
    pub src_addrs: &'a [String],
    /// `build` addr of the `heph-govet` unitchecker binary.
    pub govet_addr: &'a Addr,
    /// `.golangci.yml` file addr → `config` dep group, passed to heph-govet via
    /// `HEPH_GOVET_GOLANGCI_CONFIG`. `None` → the standard analyzer set.
    pub config_addr: Option<&'a Addr>,
    /// D15: the toolchain selector and the module's go.mod file addr, when
    /// the config enables a linter that reads them.
    pub toolchain: Option<(&'a str, Addr)>,
    /// D18: the files the config names, as fs file addrs.
    pub named_files: &'a [Addr],
}

/// Build a `go_lint` target spec.
pub fn build_lint_spec(p: LintParams) -> TargetSpec {
    let str_one = |a: &Addr| Value::List(vec![Value::String(a.format())]);

    let mut deps = unit_deps(p.transitive_libs, p.facts_libs, p.govet_addr);
    deps.insert(
        String::new(),
        Value::List(p.src_addrs.iter().cloned().map(Value::String).collect()),
    );
    if let Some(cfg) = p.config_addr {
        deps.insert("config".to_string(), str_one(cfg));
    }
    if let Some((_, go_mod)) = &p.toolchain {
        deps.insert(GO_MOD_GROUP.to_string(), str_one(go_mod));
    }
    if !p.named_files.is_empty() {
        deps.insert(
            NAMED_FILES_GROUP.to_string(),
            Value::List(
                p.named_files
                    .iter()
                    .map(|a| Value::String(a.format()))
                    .collect(),
            ),
        );
    }

    let mut config = unit_config(
        p.import_path,
        p.module_path,
        p.factors,
        p.transitive_libs,
        p.facts_libs,
    );
    if let Some((gotool, _)) = &p.toolchain {
        config.insert("gotool".to_string(), Value::String((*gotool).to_string()));
    }
    config.insert(
        "variant".to_string(),
        Value::String(p.variant.as_str().to_string()),
    );
    config.insert(
        "module_dir".to_string(),
        Value::String(p.module_dir.to_string()),
    );
    config.insert(
        "go_version".to_string(),
        Value::String(p.go_version.to_string()),
    );
    if let Some(module) = p.module {
        config.insert(
            "module_go_version".to_string(),
            Value::String(module.go_version.clone().unwrap_or_default()),
        );
    }
    if let Some(run_go) = p.run_go {
        config.insert("run_go".to_string(), Value::String(run_go.to_string()));
    }
    config.insert("deps".to_string(), Value::Map(deps.into_iter().collect()));
    config.insert(
        "out".to_string(),
        Value::Map(HashMap::from([
            (
                "facts".to_string(),
                Value::List(vec![Value::String(LINT_FACTS.to_string())]),
            ),
            (
                "report".to_string(),
                Value::List(vec![Value::String(LINT_REPORT.to_string())]),
            ),
        ])),
    );

    TargetSpec {
        addr: p.addr,
        driver: "go.lint".to_string(),
        config,
        // No labels: `_lint-analyze` is the analyze unit `lint` / `lint-check` consume, not
        // a target anyone selects. Labels are the selection surface, so it has none
        // — it is reached only as a dep.
        labels: vec![],
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

/// The dep groups every analysis unit (`go.lint` and `go.lint_facts`)
/// shares: one group per lib, `facts_*` for one with a facts target of its own
/// and `lib_*` (its archive) for any other, the std facts, and the heph-govet
/// tool. The unit's own sources and anything else are the caller's.
///
/// A facts file carries its package's types, so a lib with one is not compiled
/// for the analysis. A standard import has both: its facts are in the one std
/// facts directory, and heph-govet serves its archive to the linters that
/// type-check through go/importer (tools/heph-govet/stdexport.go).
pub(super) fn unit_deps(
    transitive_libs: &[(String, Addr)],
    facts_libs: &[(String, Addr)],
    govet_addr: &Addr,
) -> BTreeMap<String, Value> {
    let str_one = |a: &Addr| Value::List(vec![Value::String(a.format())]);

    let own_facts: BTreeSet<&str> = facts_libs
        .iter()
        .filter(|(_, facts)| !is_std_facts_addr(facts))
        .map(|(import_path, _)| import_path.as_str())
        .collect();
    // Type information only, as a compile reads it (go-early-export I4).
    let mut deps: BTreeMap<String, Value> = transitive_libs
        .iter()
        .filter(|(import_path, _)| !own_facts.contains(import_path.as_str()))
        .map(|(import_path, dep_addr)| {
            (
                import_path_to_dep_group(import_path),
                Value::List(vec![Value::String(lib_dep_ref(dep_addr, LibUse::Types))]),
            )
        })
        .collect();
    let mut std_facts: Option<&Addr> = None;
    for (import_path, lint_addr) in facts_libs {
        // Every standard import's facts are in the one std facts target: one
        // dep, whatever the number of std imports (see `unit_config`'s
        // `std_facts_imports`).
        if is_std_facts_addr(lint_addr) {
            std_facts.get_or_insert(lint_addr);
            continue;
        }
        // `|facts` selects the analyze target's facts output ONLY. Without it the
        // whole `_lint-analyze` target stages — facts *and* `lint-report.json` — and the
        // consumer, which takes the single staged path of the group, gets whichever
        // sorts first: `lint-report.json` (`-` < `.`). unitchecker then gob-decodes
        // the JSON report as facts ("unexpected EOF"). The gate is explicit the same
        // way (`|report`).
        deps.insert(
            import_path_to_facts_group(import_path),
            Value::List(vec![Value::String(format!("{}|facts", lint_addr.format()))]),
        );
    }
    if let Some(std_facts) = std_facts {
        deps.insert(
            STD_FACTS_GROUP.to_string(),
            Value::List(vec![Value::String(format!("{}|facts", std_facts.format()))]),
        );
    }
    deps.insert(GOVET_TOOL_GROUP.to_string(), str_one(govet_addr));
    deps
}

/// The config every analysis unit (`go.lint` and `go.lint_facts`) shares: the
/// package, its module, the variant's coordinates, its imports, and which of
/// them read their facts from the std facts directory.
pub(super) fn unit_config(
    import_path: &str,
    module_path: &str,
    factors: &Factors,
    transitive_libs: &[(String, Addr)],
    facts_libs: &[(String, Addr)],
) -> HashMap<String, Value> {
    // Sorted for an order-independent cache key (see GoLintDef::hash).
    let mut import_paths: Vec<String> = transitive_libs.iter().map(|(ip, _)| ip.clone()).collect();
    import_paths.sort();
    let import_paths: Vec<Value> = import_paths.into_iter().map(Value::String).collect();

    let strings = |v: &[String]| Value::List(v.iter().map(|t| Value::String(t.clone())).collect());
    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert(
        "import_path".to_string(),
        Value::String(import_path.to_string()),
    );
    config.insert(
        "module_path".to_string(),
        Value::String(module_path.to_string()),
    );
    config.insert(
        "cgo_enabled".to_string(),
        Value::Bool(crate::plugingo::factors::cgo_required(
            &factors.goos,
            factors.race,
        )),
    );
    config.insert("goos".to_string(), Value::String(factors.goos.clone()));
    config.insert("goarch".to_string(), Value::String(factors.goarch.clone()));
    if !factors.build_tags.is_empty() {
        config.insert("build_tags".to_string(), strings(&factors.build_tags));
    }
    if !factors.goexperiment.is_empty() {
        config.insert("goexperiment".to_string(), strings(&factors.goexperiment));
    }
    config.insert("import_paths".to_string(), Value::List(import_paths));
    let mut std_facts_imports: Vec<&str> = facts_libs
        .iter()
        .filter(|(_, a)| is_std_facts_addr(a))
        .map(|(ip, _)| ip.as_str())
        .collect();
    if !std_facts_imports.is_empty() {
        std_facts_imports.sort_unstable();
        std_facts_imports.dedup();
        config.insert(
            "std_facts_imports".to_string(),
            Value::List(
                std_facts_imports
                    .into_iter()
                    .map(|ip| Value::String(ip.to_string()))
                    .collect(),
            ),
        );
    }
    config
}

/// The deps every report consumer (the gate and the fixer) declares: the
/// `report` output of each per-variant analyze target, and the module's
/// `.golangci.yml` as the hash-only `config` dep (see [`report_consumer_inputs`])
/// so a config change re-keys the consumer directly.
fn report_deps(reports: &[ReportDep], config_addr: Option<&Addr>) -> BTreeMap<String, Value> {
    let mut deps = BTreeMap::from([(
        "report".to_string(),
        Value::List(
            reports
                .iter()
                .map(|r| Value::String(format!("{}|report", r.analyze.format())))
                .collect(),
        ),
    )]);
    if let Some(cfg) = config_addr {
        deps.insert(
            "config".to_string(),
            Value::List(vec![Value::String(cfg.format())]),
        );
    }
    deps
}

/// One analyze unit a report consumer reads.
#[derive(Debug, Clone)]
pub struct ReportDep {
    /// The `_lint-analyze` target (any variant: plain, test or xtest).
    pub analyze: Addr,
    /// The build (GOOS/GOARCH/tags variant) it analyzed. A plain unit and the
    /// test unit of the same build share it: under `run.tests` the consumer
    /// drops a plain report when its build has a test report (A3).
    pub build: String,
}

/// The consumer config shared by the gate and the fixer: `deps` and
/// `report_builds`, parallel to `deps.report`.
fn report_consumer_config(
    reports: &[ReportDep],
    deps: BTreeMap<String, Value>,
) -> HashMap<String, Value> {
    HashMap::from([
        ("deps".to_string(), Value::Map(deps.into_iter().collect())),
        (
            "report_builds".to_string(),
            Value::List(
                reports
                    .iter()
                    .map(|r| Value::String(r.build.clone()))
                    .collect(),
            ),
        ),
    ])
}

/// Build the user-facing `lint` gate spec. Depends on the `report` output of the
/// analyze target (`_lint-analyze`) and fails the build when it contains findings.
///
/// `config_addr` (the module's `.golangci.yml`) is attached as a hash-only dep
/// so any config change re-keys the gate directly — not just transitively
/// through `_lint-analyze`'s report.
pub fn build_lint_gate_spec(
    addr: Addr,
    reports: &[ReportDep],
    config_addr: Option<&Addr>,
) -> TargetSpec {
    let config = report_consumer_config(reports, report_deps(reports, config_addr));

    TargetSpec {
        addr,
        driver: listed::DRIVER_LINT_GATE.to_string(),
        config,
        // The read-only checker (`lint-check`): `go-lint-check` selects it among go
        // targets, `lint-check` selects every language's checker at once
        // (`--label lint-check //...`). The plain `lint` label belongs to the fixer.
        labels: listed::owned(listed::LINT_CHECK),
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

/// Build the user-facing `lint` (fixer) spec. Depends on the `report` output of
/// every per-variant analyze target (`_lint-analyze`) plus the package's own
/// `.go` sources, applies each diagnostic's suggested fix, and rewrites the
/// sources in place (codegen).
///
/// `src_addrs` are the source file target addresses (the `""` dep group, staged
/// writable and rewritten); `go_files` are their basenames (the declared
/// `in_place` outputs). The two are the same files viewed as addr vs. filename.
/// Both are the *union* across variants, so a file only one variant's build
/// constraints admit is still fixable.
pub fn build_lint_fix_spec(
    addr: Addr,
    reports: &[ReportDep],
    src_addrs: &[String],
    go_files: &[String],
    config_addr: Option<&Addr>,
) -> TargetSpec {
    let mut deps = report_deps(reports, config_addr);
    deps.insert(
        String::new(),
        Value::List(src_addrs.iter().cloned().map(Value::String).collect()),
    );

    let mut config = report_consumer_config(reports, deps);
    config.insert(
        "out".to_string(),
        Value::Map(HashMap::from([(
            "src".to_string(),
            Value::List(go_files.iter().cloned().map(Value::String).collect()),
        )])),
    );

    TargetSpec {
        addr,
        driver: listed::DRIVER_LINT_FIX.to_string(),
        config,
        // The plain `lint` target is the FIXER, so it owns the plain labels:
        // `go-lint` (this language's) and `lint` (every language's), plus `fix` for
        // a fixers-only sweep. Checking without rewriting is `lint-check`.
        labels: listed::owned(listed::LINT),
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htpkg::PkgBuf;
    use hplugin::driver::targetdef::path::Content;

    const V: &str = crate::plugingo::toolchain::DEFAULT_GO_VERSION;

    use crate::plugingo::deps::{dep_origin, ordered_dep_origin};

    /// The input of origin `origin`, produced by `producer`, its list file
    /// naming `file`.
    fn staged_from(
        dir: &std::path::Path,
        origin: &str,
        producer: &str,
        file: &std::path::Path,
    ) -> hdriver_support::driver_managed::ManagedRunInput {
        let list = dir.join(format!("{}.list", origin.replace('|', "_")));
        std::fs::write(&list, format!("{}\n", file.display())).expect("write list");
        hdriver_support::driver_managed::ManagedRunInput {
            input: hplugin::driver::RunInput {
                artifact: hplugin::driver::inputartifact::InputArtifact {
                    r#type: hplugin::driver::inputartifact::Type::Dep,
                    origin_id: origin.to_string(),
                    // Never read: the lookup goes through the list file.
                    content: Arc::new(hcore::hartifactcontent::FileContent::new("unused")),
                },
                hash: Default::default(),
                origin_id: origin.to_string(),
                source_addr: hmodel::htaddr::parse_addr(producer).expect("addr"),
                filters: vec![],
                annotations: Default::default(),
            },
            list_path: Some(list.into()),
            unpack_root: std::path::PathBuf::new(),
            stage: None,
        }
    }

    /// [`unit_imports`]'s error for `import_paths` / `std_facts_imports`
    /// over `inputs`, the def declaring one dep in each of `groups`.
    fn unit_imports_error(
        ws: &std::path::Path,
        groups: &[&str],
        inputs: Vec<hdriver_support::driver_managed::ManagedRunInput>,
        import_paths: &[&str],
        std_facts_imports: &[&str],
    ) -> anyhow::Error {
        let def = TargetDef::default();
        let id = "t".to_string();
        let req = ManagedRunRequest {
            request: hplugin::driver::RunRequest::new(&id, &def, std::path::PathBuf::new()),
            sandbox_dir: std::path::PathBuf::new(),
            sandbox_ws_dir: ws.to_path_buf(),
            sandbox_pkg_dir: ws.to_path_buf(),
            inputs,
        };
        let deps = crate::plugingo::deps::tests::sets(groups);
        let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        match unit_imports(
            &req,
            &deps,
            &strings(import_paths),
            &strings(std_facts_imports),
        ) {
            Ok(_) => panic!("unit_imports succeeded"),
            Err(e) => e,
        }
    }

    /// A dependency's facts dep that staged something other than a facts
    /// file names the import and the target that produced it.
    #[test]
    fn a_wrong_facts_file_names_the_import_and_its_producer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ip = "example.com/dep";
        let facts = import_path_to_facts_group(ip);
        let archive = dir.path().join("dep.a");
        std::fs::write(&archive, "").expect("write archive");
        let inputs = vec![staged_from(
            dir.path(),
            &dep_origin(&facts),
            "//dep:_lint-facts",
            &archive,
        )];
        let err = unit_imports_error(dir.path(), &[&facts], inputs, &[ip], &[]);
        assert_eq!(
            err.to_string(),
            format!(
                "the analysis facts of import example.com/dep, from //dep:_lint-facts, are {}, \
                 not a lint.facts: the facts dep must select that target's `facts` output group",
                archive.display()
            )
        );
    }

    /// A standard import the std facts target wrote nothing for names the
    /// import and that target, in the user's terms rather than a dep group's.
    #[test]
    fn missing_std_facts_name_the_import_and_the_std_facts_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let facts_dir = dir.path().join("std-facts");
        std::fs::create_dir_all(&facts_dir).expect("mkdir");
        let inputs = vec![staged_from(
            dir.path(),
            &dep_origin(STD_FACTS_GROUP),
            "//@heph/go/std:_lint-facts",
            &facts_dir,
        )];
        let err = unit_imports_error(dir.path(), &[STD_FACTS_GROUP], inputs, &[], &["fmt"]);
        assert_eq!(
            err.to_string(),
            "no analysis facts for import fmt: //@heph/go/std:_lint-facts wrote none for it, or \
             was not staged"
        );
    }

    /// heph-govet's stdout is the report it returns — `lint-report.json` — and
    /// never the log; its stderr reaches the writers under `log_capture`.
    #[tokio::test]
    async fn govet_report_is_returned_and_its_stderr_is_the_log() {
        use crate::plugingo::tool_log::test_support::Shared;
        use hdriver_support::run_log::RunLog;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let govet = dir.path().join("heph-govet");
        std::fs::write(
            &govet,
            "#!/bin/sh\nprintf '{\"a\":{}}'\necho 'loading analyzers' >&2\n",
        )
        .expect("write fake govet");
        std::fs::set_permissions(&govet, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let (out, err) = (Shared::default(), Shared::default());
        let mut log = ToolLog::Captured(RunLog::captured(Some(out.writer()), Some(err.writer())));
        let ct = hcore::hasync::StdCancellationToken::new();
        let report = exec_govet(
            &govet,
            vec![OsString::from("-json")],
            &HashMap::new(),
            dir.path(),
            &mut log,
            hexecrunner::RunnerRef::local(),
            &ct,
        )
        .await
        .expect("govet");
        assert_eq!(report, b"{\"a\":{}}");
        assert_eq!(out.text(), "", "the report is data, never the log");
        assert_eq!(err.text(), "loading analyzers\n");
    }

    fn factors() -> Factors {
        Factors {
            goos: "linux".into(),
            goarch: "amd64".into(),
            build_tags: vec![],
            ..Default::default()
        }
    }

    fn addr(name: &str) -> Addr {
        Addr::new(PkgBuf::from("mylib"), name.to_string(), Default::default())
    }

    fn govet() -> Addr {
        Addr::new(
            PkgBuf::from("tools/heph-govet"),
            "build".to_string(),
            Default::default(),
        )
    }

    fn lib(ip: &str, name: &str) -> (String, Addr) {
        (
            ip.to_string(),
            Addr::new(PkgBuf::from("dep"), name.to_string(), Default::default()),
        )
    }

    fn spec(libs: &[(String, Addr)], facts: &[(String, Addr)]) -> TargetSpec {
        spec_cfg(libs, facts, None)
    }

    /// The plugin's `runner:` config-yaml option reaches a generated target.
    /// Nothing populates the `runner` spec field for provider-generated Go
    /// targets, so the option is the only path to a non-host runner here.
    #[tokio::test]
    async fn the_driver_default_runner_reaches_the_parsed_inputs() {
        let ct = hcore::hasync::StdCancellationToken::new();
        let def = GoLintDriver::new()
            .with_default_runner(Some("//tools/devenv:runner".to_string()))
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: std::sync::Arc::new(spec(&[], &[])),
                },
                &ct,
            )
            .await
            .expect("parse")
            .target_def;
        let runner: Vec<_> = def
            .inputs
            .iter()
            .filter(|i| i.origin_id == crate::plugingo::runner::RUNNER_ORIGIN)
            .collect();
        assert_eq!(
            runner.len(),
            1,
            "expected exactly one runner input, got {}",
            runner.len()
        );
        let input = runner.first().expect("runner input");
        assert_eq!(input.r#ref.r#ref.format(), "//tools/devenv:runner");
        assert!(input.hashed, "must key the cache");
        assert!(!input.runtime, "must not reach the sandbox");
    }

    fn spec_cfg(
        libs: &[(String, Addr)],
        facts: &[(String, Addr)],
        config_addr: Option<&Addr>,
    ) -> TargetSpec {
        spec_module(libs, facts, config_addr, None)
    }

    fn spec_module(
        libs: &[(String, Addr)],
        facts: &[(String, Addr)],
        config_addr: Option<&Addr>,
        module: Option<&GoModule>,
    ) -> TargetSpec {
        let g = govet();
        build_lint_spec(LintParams {
            addr: addr("lint"),
            import_path: "example.com/mylib",
            module_path: "example.com",
            module_dir: "",
            variant: LintVariant::Plain,
            factors: &factors(),
            go_version: V,
            module,
            run_go: None,
            transitive_libs: libs,
            facts_libs: facts,
            src_addrs: &["//mylib:a.go".to_string()],
            govet_addr: &g,
            config_addr,
            toolchain: None,
            named_files: &[],
        })
    }

    fn deps_map(s: &TargetSpec) -> HashMap<String, Vec<String>> {
        match s.config.get("deps").unwrap() {
            Value::Map(m) => m
                .iter()
                .map(|(k, v)| {
                    let list = match v {
                        Value::List(l) => l
                            .iter()
                            .map(|x| match x {
                                Value::String(s) => s.clone(),
                                _ => panic!("dep entry not a string"),
                            })
                            .collect(),
                        _ => panic!("dep group not a list"),
                    };
                    (k.clone(), list)
                })
                .collect(),
            _ => panic!("deps not a map"),
        }
    }

    /// D3: the cfg `GoVersion` is the module's language, as cmd/go's vet
    /// writes it; with no module it is empty, never the toolchain's version.
    #[tokio::test]
    async fn vet_cfg_go_version_follows_module() {
        async fn cfg_go_version(module: Option<&GoModule>) -> String {
            let ct = hcore::hasync::StdCancellationToken::new();
            let def = GoLintDriver::new()
                .parse(
                    ParseRequest {
                        request_id: "t".to_string(),
                        target_spec: std::sync::Arc::new(spec_module(&[], &[], None, module)),
                    },
                    &ct,
                )
                .await
                .expect("parse")
                .target_def;
            unitchecker_go_version(def.def_de::<GoLintDef>())
        }
        let module = |v: Option<&str>| GoModule {
            path: "example.com/mylib".to_string(),
            version: None,
            dir: None,
            go_version: v.map(str::to_string),
        };
        assert_eq!(
            cfg_go_version(Some(&module(Some("1.21.3")))).await,
            "go1.21"
        );
        assert_eq!(cfg_go_version(Some(&module(Some("1.27")))).await, "go1.27");
        assert_eq!(cfg_go_version(Some(&module(None))).await, "go1.16");
        assert_eq!(cfg_go_version(None).await, "");
    }

    #[test]
    fn driver_is_go_lint() {
        assert_eq!(spec(&[], &[]).driver, "go.lint");
    }

    #[test]
    fn sources_in_default_group() {
        assert_eq!(
            deps_map(&spec(&[], &[])).get("").unwrap(),
            &vec!["//mylib:a.go".to_string()]
        );
    }

    #[test]
    fn govet_tool_group_present() {
        assert!(deps_map(&spec(&[], &[])).contains_key(GOVET_TOOL_GROUP));
    }

    #[test]
    fn lib_group_for_each_transitive_archive() {
        let l = lib("fmt", "fmt");
        let s = spec(std::slice::from_ref(&l), &[]);
        assert!(deps_map(&s).contains_key("lib_fmt"));
    }

    // A dep with a facts target of its own contributes that and not its archive,
    // so linting its importer does not compile it.
    #[test]
    fn a_lib_with_facts_contributes_no_archive() {
        let archive = lib("example.com/dep", "build_lib");
        let factsdep = (
            "example.com/dep".to_string(),
            Addr::new(PkgBuf::from("dep"), "lint".to_string(), Default::default()),
        );
        let s = spec(
            std::slice::from_ref(&archive),
            std::slice::from_ref(&factsdep),
        );
        let m = deps_map(&s);
        assert!(!m.contains_key("lib_example_com_dep"), "archive group");
        assert!(m.contains_key("facts_example_com_dep"), "facts group");
    }

    // A standard import keeps its archive beside the shared std facts: some
    // linters type-check it through go/importer, which reads only archives.
    #[test]
    fn a_std_lib_contributes_its_archive_and_the_std_facts() {
        let archive = lib("fmt", "build_lib");
        let facts = (
            "fmt".to_string(),
            super::super::driver_lint_std_facts::std_facts_addr(Default::default()),
        );
        let m = deps_map(&spec(
            std::slice::from_ref(&archive),
            std::slice::from_ref(&facts),
        ));
        assert!(m.contains_key("lib_fmt"), "archive group");
        assert!(m.contains_key(STD_FACTS_GROUP), "std facts group");
    }

    /// A facts dep must select the analyze target's `facts` output group. Staging the
    /// whole `_lint-analyze` target would also stage `lint-report.json`, which sorts *before*
    /// `lint.facts` (`-` < `.`), so the consumer — which takes the single staged path
    /// of the group — would hand the JSON report to unitchecker as gob facts and fail
    /// with "unexpected EOF".
    #[test]
    fn facts_deps_select_the_facts_output_group() {
        let factsdep = (
            "example.com/dep".to_string(),
            Addr::new(
                PkgBuf::from("dep"),
                "_lint-analyze".to_string(),
                Default::default(),
            ),
        );
        let s = spec(&[], std::slice::from_ref(&factsdep));
        let m = deps_map(&s);
        let facts = m
            .get("facts_example_com_dep")
            .and_then(|v| v.first())
            .expect("one facts dep");
        assert!(
            facts.ends_with("|facts"),
            "facts dep must select the facts output, else the report stages too: {facts}"
        );
    }

    #[test]
    fn no_facts_group_when_dep_not_linted() {
        let archive = lib("fmt", "build_lib");
        let s = spec(std::slice::from_ref(&archive), &[]);
        assert!(!deps_map(&s).contains_key("facts_fmt"));
    }

    #[test]
    fn declares_facts_and_report_outputs() {
        let s = spec(&[], &[]);
        let out = match s.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!("out not a map"),
        };
        assert!(out.contains_key("facts"));
        assert!(out.contains_key("report"));
    }

    /// `_lint-analyze` is the analyze unit `lint`/`lint-check` consume, not something anyone
    /// selects: no labels at all, so no label sweep can reach it.
    #[test]
    fn analyze_unit_has_no_labels() {
        assert!(spec(&[], &[]).labels.is_empty());
    }

    /// `lint` fixes and `lint-check` only reports, and the labels say so: the fixer
    /// owns the plain `go-lint`/`lint` labels (plus `fix`), the checker owns
    /// `go-lint-check`/`lint-check`. So `--label lint-check` can never rewrite source.
    #[test]
    fn check_and_fix_labels_separate_checking_from_fixing() {
        let analyze = report_dep("", Default::default());
        let check = build_lint_gate_spec(addr("lint-check"), std::slice::from_ref(&analyze), None);
        assert_eq!(check.labels, vec!["go-lint-check", "lint-check"]);

        let fix = build_lint_fix_spec(
            addr("lint"),
            std::slice::from_ref(&analyze),
            &["//mylib:a.go".to_string()],
            &["a.go".to_string()],
            None,
        );
        assert_eq!(fix.labels, vec!["go-lint", "lint", "fix"]);
        assert!(
            !check.labels.contains(&"fix".to_string()),
            "a `--label fix` sweep must not pick up the read-only checker"
        );
    }

    #[test]
    fn config_group_present_only_when_config_addr_given() {
        assert!(!deps_map(&spec(&[], &[])).contains_key("config"));
        let cfg = Addr::new(
            PkgBuf::from(""),
            ".golangci.yml".to_string(),
            Default::default(),
        );
        let s = spec_cfg(&[], &[], Some(&cfg));
        assert!(deps_map(&s).contains_key("config"));
    }

    #[test]
    fn import_path_in_config() {
        match spec(&[], &[]).config.get("import_path").unwrap() {
            Value::String(s) => assert_eq!(s, "example.com/mylib"),
            _ => panic!("import_path not a string"),
        }
    }

    // ---- gate ----

    /// A v2 report: `heph:meta` plus `pkgs` (`{"<pkg>": {"<linter>": [...]}}`).
    fn v2_report(
        variant: &str,
        run_tests: bool,
        max_issues_per_linter: i64,
        max_same_issues: i64,
        pkgs: serde_json::Value,
    ) -> Vec<u8> {
        let mut doc = pkgs;
        doc.as_object_mut().expect("pkgs is an object").insert(
            REPORT_META_KEY.to_string(),
            serde_json::json!({
                "report": REPORT_VERSION,
                "variant": variant,
                "run_tests": run_tests,
                "max_issues_per_linter": max_issues_per_linter,
                "max_same_issues": max_same_issues,
            }),
        );
        serde_json::to_vec(&doc).unwrap()
    }

    /// A plain, `run.tests`, default-caps report of `pkgs`.
    fn report_of(pkgs: serde_json::Value) -> Vec<u8> {
        v2_report("plain", true, 50, 3, pkgs)
    }

    /// One finding of `linter` at `file:line:1`.
    fn finding(linter: &str, file: &str, line: u64, message: &str) -> serde_json::Value {
        serde_json::json!({
            "linter": linter, "posn": format!("{file}:{line}:1"), "file": file,
            "line": line, "column": 1, "message": message,
        })
    }

    /// Select `reports` (each with its build) and return what the gate prints.
    fn gate_of(reports: &[(&str, Vec<u8>)]) -> GateFindings {
        let staged = reports
            .iter()
            .map(|(build, json)| StagedReport {
                build: (*build).to_string(),
                report: parse_report(json).unwrap(),
            })
            .collect();
        gate_findings(&select_reports(staged).unwrap())
    }

    #[test]
    fn gate_report_with_only_the_marker_has_no_findings() {
        let g = gate_of(&[("", report_of(serde_json::json!({})))]);
        assert_eq!(g.total, 0);
        assert_eq!(g.message("p"), None);
    }

    /// A report with suppression records under `heph:meta.suppressed`.
    fn report_with_suppressed(
        variant: &str,
        pkgs: serde_json::Value,
        suppressed: serde_json::Value,
    ) -> Vec<u8> {
        let mut doc: serde_json::Value =
            serde_json::from_slice(&v2_report(variant, true, 50, 3, pkgs)).unwrap();
        doc[REPORT_META_KEY]["suppressed"] = suppressed;
        serde_json::to_vec(&doc).unwrap()
    }

    /// A18: the failing gate's message ends with the suppressed count of the
    /// reports it kept and the command that lists them. The plain report its
    /// test variant replaces (A3) takes its records with it; an unknown reason
    /// still counts.
    #[test]
    fn gate_message_counts_the_kept_reports_suppressions() {
        let findings = serde_json::json!({"example.com/m": {"errcheck": [
            finding("errcheck", "m/a.go", 1, "unchecked error"),
        ]}});
        let plain = report_with_suppressed(
            "plain",
            findings.clone(),
            serde_json::json!({"nolint": {"count": 100, "sample": []}}),
        );
        let test = report_with_suppressed(
            "test",
            findings.clone(),
            serde_json::json!({
                "nolint": {"count": 2, "sample": [
                    {"linter": "gosec", "posn": "m/a.go:9:2", "message": "G101", "by": "//nolint:gosec", "at": "m/a.go:9"},
                    {"linter": "gosec", "posn": "m/b.go:3:2", "message": "G101", "by": "//nolint:gosec", "at": "m/b.go:3"},
                ]},
                "some_future_reason": {"count": 1},
            }),
        );
        // A report with no `suppressed` key at all decodes, and counts 0.
        let other_build = report_of(findings);

        let g = gate_of(&[("v=a", plain), ("v=a", test), ("v=b", other_build)]);
        assert_eq!(
            g.suppressed, 3,
            "the dropped plain report's 100 are not counted"
        );
        let msg = g.message("m").unwrap();
        assert!(
            msg.ends_with(
                "\n3 findings suppressed; run \
                 `heph run //m:lint-inspect --cat-out --output text` for why"
            ),
            "{msg}"
        );
        // One is singular.
        let one = GateFindings { suppressed: 1, ..g };
        assert!(
            one.message("a/b").unwrap().ends_with(
                "\n1 finding suppressed; run \
                 `heph run //a/b:lint-inspect --cat-out --output text` for why"
            ),
            "{msg}"
        );
    }

    /// A18: a failing gate with nothing suppressed prints no suppressed line;
    /// its message ends with its last finding.
    #[test]
    fn gate_message_has_no_suppressed_line_for_zero() {
        let findings = serde_json::json!({"example.com/m": {"errcheck": [
            finding("errcheck", "m/a.go", 1, "unchecked error"),
        ]}});
        let g = gate_of(&[("v=a", report_of(findings))]);
        assert_eq!(g.suppressed, 0);
        assert_eq!(
            g.message("m").as_deref(),
            Some("lint found 1 issue(s):\nm/a.go:1:1: unchecked error (errcheck)")
        );
    }

    /// A suppression every build sees is one suppression, as one finding
    /// every build reports is one finding; records only one build sees add
    /// up. A build whose sample is cut still counts at least its own count.
    #[test]
    fn suppressed_counts_a_record_every_build_sees_once() {
        let a9 = serde_json::json!({"linter": "gosec", "posn": "m/a.go:9:2", "message": "G101", "by": "//nolint:gosec", "at": "m/a.go:9"});
        let b3 = serde_json::json!({"linter": "gosec", "posn": "m/b.go:3:2", "message": "G101", "by": "//nolint:gosec", "at": "m/b.go:3"});
        let with = |suppressed: serde_json::Value| {
            report_with_suppressed("test", serde_json::json!({}), suppressed)
        };
        let selected = |reports: Vec<(&str, Vec<u8>)>| {
            select_reports(
                reports
                    .into_iter()
                    .map(|(build, json)| StagedReport {
                        build: build.to_string(),
                        report: parse_report(&json).unwrap(),
                    })
                    .collect(),
            )
            .unwrap()
        };

        // The same record in three builds: one suppression.
        let same = serde_json::json!({"nolint": {"count": 1, "sample": [a9]}});
        let s = selected(vec![
            ("v=a", with(same.clone())),
            ("v=b", with(same.clone())),
            ("v=c", with(same)),
        ]);
        assert_eq!(suppressed_total(&s), 1);
        let merged = merged_suppressed(&s, 20);
        assert_eq!(merged["nolint"].count, 1);
        assert_eq!(merged["nolint"].omitted, 0);
        assert_eq!(merged["nolint"].sample.len(), 1);

        // A record each build alone sees (a build-constrained file): both.
        let s = selected(vec![
            (
                "v=a",
                with(serde_json::json!({"nolint": {"count": 1, "sample": [a9]}})),
            ),
            (
                "v=b",
                with(serde_json::json!({"nolint": {"count": 1, "sample": [b3]}})),
            ),
        ]);
        assert_eq!(suppressed_total(&s), 2);

        // A cut sample: the busiest build's count stands.
        let s = selected(vec![
            (
                "v=a",
                with(serde_json::json!({"nolint": {"count": 5, "omitted": 4, "sample": [a9]}})),
            ),
            (
                "v=b",
                with(serde_json::json!({"nolint": {"count": 1, "sample": [a9]}})),
            ),
        ]);
        let merged = merged_suppressed(&s, 20);
        assert_eq!(merged["nolint"].count, 5);
        assert_eq!(merged["nolint"].omitted, 4);
    }

    /// T8 (I6): the gate prints the linter the report names, the name a
    /// `//nolint:` takes; nothing infers it from the check's name.
    #[test]
    fn gate_names_the_golangci_linter_from_the_report() {
        let json = report_of(serde_json::json!({
            "example.com/mylib": {
                "gosec": [finding("gosec", "mylib/a.go", 10, "G101: Potential hardcoded credentials")],
                "forbidigo": [finding("forbidigo", "mylib/b.go", 2, "use of `fmt.Println` forbidden")],
                // The attribution is the report's, whatever the message says.
                "govet": [finding("govet", "mylib/c.go", 3, "printf: wrong arg")],
            }
        }));
        let g = gate_of(&[("", json)]);
        assert_eq!(
            g.shown,
            vec![
                "mylib/a.go:10:1: G101: Potential hardcoded credentials (gosec)",
                "mylib/b.go:2:1: use of `fmt.Println` forbidden (forbidigo)",
                "mylib/c.go:3:1: printf: wrong arg (govet)",
            ]
        );
    }

    /// A report v1 (no marker), an unknown version, and a marker with no
    /// version are refused, naming the heph-govet mismatch (A2/A16).
    #[test]
    fn gate_refuses_a_report_it_does_not_read() {
        let v1 = br#"{"example.com/mylib": {"printf": [{"posn": "a.go:1:1", "message": "m"}]}}"#;
        let empty_v1 = b"{}";
        let v3 = br#"{"heph:meta": {"report": 3, "variant": "plain", "run_tests": true,
            "max_issues_per_linter": 50, "max_same_issues": 3}}"#;
        let unversioned = br#"{"heph:meta": {"variant": "plain"}}"#;
        for (what, json) in [
            ("v1", &v1[..]),
            ("empty v1", &empty_v1[..]),
            ("v3", &v3[..]),
            ("unversioned", &unversioned[..]),
            ("empty", &b""[..]),
        ] {
            let err = parse_report(json).expect_err(what);
            let msg = format!("{err:#}");
            if what != "empty" {
                assert!(
                    msg.contains("heph-govet") && msg.contains("does not match this heph"),
                    "{what}: the error must name the heph-govet mismatch: {msg}"
                );
            }
        }
    }

    /// The gate never guesses a finding's linter: one without `linter` is an
    /// unreadable report, not a `govet` finding.
    #[test]
    fn gate_refuses_a_finding_without_its_linter() {
        let json = report_of(serde_json::json!({
            "m": {"printf": [{"posn": "a.go:1:1", "file": "a.go", "line": 1, "message": "m"}]}
        }));
        assert!(parse_report(&json).is_err());
    }

    /// Later layers add records under `heph:meta`; a reader ignores keys it does
    /// not know rather than failing (A16).
    #[test]
    fn gate_ignores_unknown_meta_keys() {
        let mut doc = serde_json::from_slice::<serde_json::Value>(&report_of(
            serde_json::json!({"m": {"gosec": [finding("gosec", "m/a.go", 1, "x")]}}),
        ))
        .unwrap();
        doc[REPORT_META_KEY]["some_later_key"] = serde_json::json!([{"reason": "nolint"}]);
        let r = parse_report(&serde_json::to_vec(&doc).unwrap()).unwrap();
        assert_eq!(r.findings.len(), 1);
    }

    /// `heph:meta.suppressed` is decoded strictly: a block of another shape
    /// (a list, a reason that is not an object, a count that is not a
    /// number) refuses the report, so the gate errors rather than passing or
    /// failing on findings it read beside a block it could not. Inside the
    /// shape, an unknown reason and a record's unknown field still decode
    /// (A16: a new reason is not a version bump).
    #[test]
    fn suppressed_block_of_another_shape_refuses_the_report() {
        let findings = serde_json::json!({"m": {"gosec": [finding("gosec", "m/a.go", 1, "x")]}});
        for bad in [
            serde_json::json!([{"reason": "nolint", "count": 1}]),
            serde_json::json!({"nolint": 3}),
            serde_json::json!({"nolint": {"count": "3"}}),
            serde_json::json!({"nolint": {"count": 1, "sample": {"posn": "m/a.go:1:1"}}}),
        ] {
            let report = report_with_suppressed("plain", findings.clone(), bad.clone());
            let err = parse_report(&report).expect_err(&format!("{bad} must be refused"));
            assert!(
                format!("{err:#}").contains("decode the lint report's \"heph:meta\""),
                "{bad}: {err:#}"
            );
        }
        let ok = report_with_suppressed(
            "plain",
            findings,
            serde_json::json!({"a_later_reason": {"count": 2, "later_field": true,
                "sample": [{"posn": "m/a.go:2:1", "later_field": 1}]}}),
        );
        let g = gate_of(&[("v=a", ok)]);
        assert_eq!((g.total, g.suppressed), (1, 2));
    }

    /// Every path is workspace-relative, written by heph-govet: the old
    /// `relativize_report_paths` is gone, and an absolute path is refused in a
    /// finding's file, its `posn` and a fix's `filename` (A16).
    #[test]
    fn report_with_an_absolute_path_is_refused() {
        let mut abs_file = finding("gosec", "/sandbox/ws/m/a.go", 1, "x");
        let abs_posn = {
            let mut f = finding("gosec", "m/a.go", 1, "x");
            f["posn"] = serde_json::json!("/sandbox/ws/m/a.go:1:1");
            f
        };
        let abs_edit = {
            let mut f = finding("gosec", "m/a.go", 1, "x");
            f["suggested_fixes"] = serde_json::json!([{"edits": [
                {"filename": "/sandbox/ws/m/a.go", "start": 0, "end": 1, "new": ""}]}]);
            f
        };
        abs_file["posn"] = serde_json::json!("m/a.go:1:1");
        for f in [abs_file, abs_posn, abs_edit] {
            let json = report_of(serde_json::json!({"m": {"gosec": [f.clone()]}}));
            let err = parse_report(&json).expect_err("an absolute path must be refused");
            assert!(format!("{err:#}").contains("/sandbox/ws/m/a.go"), "{f}");
        }
        // The same finding with relative paths reads.
        let ok =
            report_of(serde_json::json!({"m": {"gosec": [finding("gosec", "m/a.go", 1, "x")]}}));
        assert!(parse_report(&ok).is_ok());
    }

    /// D29: a `..` path leaves the workspace, so it is refused wherever a path
    /// is, as an absolute one is; a `..` inside a name is not a component.
    #[test]
    fn report_with_a_parent_dir_path_is_refused() {
        let at = |file: &str, posn: &str, edit: &str| {
            let mut f = finding("gosec", file, 1, "x");
            f["posn"] = serde_json::json!(posn);
            f["suggested_fixes"] = serde_json::json!([{"edits": [
                {"filename": edit, "start": 0, "end": 1, "new": ""}]}]);
            report_of(serde_json::json!({"m": {"gosec": [f]}}))
        };
        for (file, posn, edit, bad) in [
            ("../o/a.go", "m/a.go:1:1", "m/a.go", "../o/a.go"),
            ("m/a.go", "m/../../a.go:1:1", "m/a.go", "m/../../a.go:1:1"),
            ("m/a.go", "m/a.go:1:1", "m/../../a.go", "m/../../a.go"),
        ] {
            let err = parse_report(&at(file, posn, edit)).expect_err("a `..` path must be refused");
            let err = format!("{err:#}");
            assert!(
                err.contains("outside the workspace") && err.contains(bad),
                "{err}"
            );
        }
        assert!(parse_report(&at("m/a..b.go", "m/a..b.go:1:1", "m/a..b.go")).is_ok());
    }

    /// T9 (D13): the default caps (50 per linter, 3 of one message) and an
    /// override, applied over merged reports after the sort, to the message
    /// only: the count and pass/fail see every finding.
    #[test]
    fn gate_applies_golangci_issue_caps() {
        // Five of one message (max-same-issues 3 hides 2), spread over two
        // build variants' reports so the caps apply to the merge.
        let same = |file: &str, line| finding("errcheck", file, line, "unchecked error");
        let a = report_of(serde_json::json!({"m": {"errcheck": [
            same("m/b.go", 1), same("m/a.go", 2), same("m/a.go", 1),
        ]}}));
        let b = report_of(serde_json::json!({"m": {"errcheck": [
            same("m/c.go", 1), same("m/c.go", 2),
        ]}}));
        let g = gate_of(&[("linux", a.clone()), ("darwin", b.clone())]);
        assert_eq!(g.total, 5, "caps never change the count");
        assert_eq!(
            g.shown,
            vec![
                "m/a.go:1:1: unchecked error (errcheck)",
                "m/a.go:2:1: unchecked error (errcheck)",
                "m/b.go:1:1: unchecked error (errcheck)",
            ],
            "the first three after the (file, line, col) sort"
        );
        assert_eq!(g.hidden, vec!["2 more hidden by max-same-issues: 3"]);
        let msg = g.message("m").unwrap();
        assert!(msg.starts_with("lint found 5 issue(s):"), "{msg}");
        // Nothing suppressed: no suppressed line.
        assert!(
            msg.ends_with("\n2 more hidden by max-same-issues: 3"),
            "{msg}"
        );

        // Overrides: max-issues-per-linter 2 over distinct messages, and
        // max-same-issues 0 (no limit).
        let distinct = v2_report(
            "plain",
            true,
            2,
            0,
            serde_json::json!({"m": {
                "gosec": [finding("gosec", "m/a.go", 1, "one"), finding("gosec", "m/a.go", 2, "two"),
                          finding("gosec", "m/a.go", 3, "three")],
                "errcheck": [finding("errcheck", "m/a.go", 4, "four")],
            }}),
        );
        let g = gate_of(&[("", distinct)]);
        assert_eq!(g.total, 4);
        assert_eq!(
            g.shown,
            vec![
                "m/a.go:1:1: one (gosec)",
                "m/a.go:2:1: two (gosec)",
                "m/a.go:4:1: four (errcheck)",
            ]
        );
        assert_eq!(g.hidden, vec!["1 more hidden by max-issues-per-linter: 2"]);

        // Both caps 0: nothing hidden.
        let unlimited = v2_report(
            "plain",
            true,
            0,
            0,
            serde_json::json!({"m": {"errcheck": [same("m/a.go", 1), same("m/a.go", 2),
                same("m/a.go", 3), same("m/a.go", 4)]}}),
        );
        let g = gate_of(&[("", unlimited)]);
        assert_eq!((g.total, g.shown.len()), (4, 4));
        assert!(g.hidden.is_empty());
    }

    /// The fixer is uncapped: every finding's fix applies, whatever the caps
    /// hide from the gate's message (D13).
    #[test]
    fn fix_ignores_the_issue_caps() {
        let fixed = |line: u64, start: usize| {
            let mut f = finding("errcheck", "m/a.go", line, "unchecked error");
            f["suggested_fixes"] = serde_json::json!([{"edits": [
                {"filename": "m/a.go", "start": start, "end": start + 1, "new": "X"}]}]);
            f
        };
        let json = v2_report(
            "plain",
            true,
            1,
            1,
            serde_json::json!({"m": {"errcheck": [fixed(1, 0), fixed(2, 2), fixed(3, 4)]}}),
        );
        let merged = merge_report_edits(&[parse_report(&json).unwrap()]).unwrap();
        assert_eq!(merged.get("a.go").map(Vec::len), Some(3));
    }

    /// The A3 cases: `run.tests` true keeps the test unit over the plain one of
    /// the same build (and the xtest beside it); false keeps only plain; a
    /// build with no test unit keeps its plain report.
    #[test]
    fn gate_keeps_the_variants_golangci_lint_would_lint() {
        let unit = |variant: &str, run_tests: bool, file: &str| {
            v2_report(
                variant,
                run_tests,
                50,
                3,
                serde_json::json!({"m": {"unused": [finding("unused", file, 1, variant)]}}),
            )
        };
        let files = |g: GateFindings| -> Vec<String> {
            g.shown
                .into_iter()
                .map(|s| s.split(':').next().unwrap().to_string())
                .collect()
        };

        // run.tests true: linux has a test unit, so its plain report goes;
        // darwin has none, so its plain report stays. The xtest stays.
        let g = gate_of(&[
            ("linux", unit("plain", true, "m/plain_linux.go")),
            ("linux", unit("test", true, "m/test_linux.go")),
            ("linux", unit("xtest", true, "m/xtest_linux.go")),
            ("darwin", unit("plain", true, "m/plain_darwin.go")),
        ]);
        assert_eq!(
            files(g),
            vec!["m/plain_darwin.go", "m/test_linux.go", "m/xtest_linux.go"]
        );

        // An xtest alone does not drop the plain unit (golangci keys the drop on
        // the test unit's package path, and the xtest's is `m_test`).
        let g = gate_of(&[
            ("", unit("plain", true, "m/plain.go")),
            ("", unit("xtest", true, "m/xtest.go")),
        ]);
        assert_eq!(files(g), vec!["m/plain.go", "m/xtest.go"]);

        // run.tests false: only the plain units.
        let g = gate_of(&[
            ("linux", unit("plain", false, "m/plain_linux.go")),
            ("linux", unit("test", false, "m/test_linux.go")),
            ("linux", unit("xtest", false, "m/xtest_linux.go")),
        ]);
        assert_eq!(files(g), vec!["m/plain_linux.go"]);

        // A package with no test unit at all.
        let g = gate_of(&[("linux", unit("plain", true, "m/plain_linux.go"))]);
        assert_eq!(files(g), vec!["m/plain_linux.go"]);
    }

    /// Reports of one package come from one config: disagreeing on
    /// `run.tests` or the caps is a mismatch, never reconciled.
    #[test]
    fn gate_refuses_reports_that_disagree_on_their_config() {
        let staged = [
            v2_report("plain", true, 50, 3, serde_json::json!({})),
            v2_report("test", false, 50, 3, serde_json::json!({})),
        ]
        .iter()
        .map(|json| StagedReport {
            build: String::new(),
            report: parse_report(json).unwrap(),
        })
        .collect();
        let err = select_reports(staged).expect_err("disagreeing reports");
        assert!(format!("{err:#}").contains("disagree"));
    }

    /// The fixer applies the edits of the reports the gate keeps (A3): the
    /// discarded plain unit's fix does not reach the source.
    #[test]
    fn fix_reads_only_the_kept_variants() {
        let with_fix = |variant: &str, new: &str| {
            let mut f = finding("unused", "m/a.go", 1, "x");
            f["suggested_fixes"] = serde_json::json!([{"edits": [
                {"filename": "m/a.go", "start": 0, "end": 1, "new": new}]}]);
            v2_report(
                variant,
                true,
                50,
                3,
                serde_json::json!({"m": {"unused": [f]}}),
            )
        };
        let staged = [("plain", "P"), ("test", "T")]
            .iter()
            .map(|(variant, new)| StagedReport {
                build: "linux".to_string(),
                report: parse_report(&with_fix(variant, new)).unwrap(),
            })
            .collect();
        let selected = select_reports(staged).unwrap();
        let merged = merge_report_edits(&selected.reports).unwrap();
        let a = merged.get("a.go").unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].new, "T");
    }

    /// `report_builds` must name one build per report dep, or none.
    #[test]
    fn report_builds_must_match_the_report_deps() {
        let deps = HashMap::from([("report".to_string(), vec!["a".to_string(), "b".to_string()])]);
        assert!(report_builds(&deps, vec![], "g").is_ok());
        assert!(report_builds(&deps, vec!["x".into(), "y".into()], "g").is_ok());
        assert!(report_builds(&deps, vec!["x".into()], "g").is_err());
    }

    // ---- analyze: flags and cfg (A9/A13) ----

    fn lint_def() -> GoLintDef {
        GoLintDef {
            import_path: "example.com/m/p".into(),
            goos: "darwin".into(),
            goarch: "arm64".into(),
            go_version: V.into(),
            lang: None,
            run_go: String::new(),
            build_tags: vec![],
            goexperiment: vec!["aliastypeparams".into(), "synctest".into()],
            cgo_enabled: false,
            module_path: "example.com/m".into(),
            module_dir: "m".into(),
            variant: LintVariant::Test,
            import_paths: vec![],
            std_facts_imports: vec![],
            toolchain: None,
            runner: None,
            deps: DepGroups::default(),
        }
    }

    /// D15's staged toolchain, go.mod and scratch dir go as `-heph-*` flags
    /// before the cfg, and only when staged.
    #[test]
    fn govet_args_pass_the_staged_toolchain() {
        let go = LintGo {
            goroot: "/sb/tc/go".into(),
            go_mod: "/sb/ws/m/go.mod".into(),
            tmp: "/sb/govet-go".into(),
        };
        let args = govet_args(
            &lint_def(),
            std::path::Path::new("/sb/ws"),
            std::path::Path::new("c"),
            Some(&go),
        );
        let tail: Vec<&str> = args[args.len() - 5..]
            .iter()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert_eq!(
            tail,
            vec![
                "-heph-module-dir=/sb/ws/m",
                "-heph-goroot=/sb/tc/go",
                "-heph-gomod=/sb/ws/m/go.mod",
                "-heph-gotmp=/sb/govet-go",
                "c"
            ]
        );
    }

    /// D15: the toolchain moves the def hash only when staged, and a parse
    /// stages it as a hashed tool input, with go.mod and the named files as
    /// hashed deps (D18).
    #[tokio::test]
    async fn the_d15_toolchain_and_d18_files_are_hashed_inputs_only_when_staged() {
        let base = hash_of(&lint_def());
        let staging = |gotool: &str| {
            hash_of(&GoLintDef {
                toolchain: Some(LintToolchain {
                    gotool: gotool.into(),
                    toolchain_probe: None,
                }),
                ..lint_def()
            })
        };
        assert_ne!(staging(V), base, "a staged toolchain moves the hash");
        assert_ne!(staging("host"), staging(V), "per toolchain");
        assert_ne!(staging("host"), staging("//tools:go"), "per kind");
        assert_eq!(
            staging("//tools:go"),
            staging("//sdk/new:golang"),
            "the target's address is not in the hash"
        );

        let go_mod = Addr::new(
            PkgBuf::from("@heph/fs"),
            "file".to_string(),
            BTreeMap::from([("f".to_string(), "go.mod".to_string())]),
        );
        let rules = Addr::new(
            PkgBuf::from("@heph/fs"),
            "file".to_string(),
            BTreeMap::from([("f".to_string(), "rules/r.go".to_string())]),
        );
        let spec = |toolchain: bool| {
            build_lint_spec(LintParams {
                addr: addr("_lint-analyze"),
                import_path: "example.com/mylib",
                module_path: "example.com",
                module_dir: "",
                variant: LintVariant::Plain,
                factors: &factors(),
                go_version: V,
                module: None,
                run_go: None,
                transitive_libs: &[],
                facts_libs: &[],
                src_addrs: &[],
                govet_addr: &govet(),
                config_addr: None,
                toolchain: toolchain.then(|| (V, go_mod.clone())),
                named_files: if toolchain {
                    std::slice::from_ref(&rules)
                } else {
                    &[]
                },
            })
        };
        let token = hcore::hasync::StdCancellationToken::new();
        let parse = |s: TargetSpec| {
            let token = &token;
            async move {
                GoLintDriver::new()
                    .with_host(crate::plugingo::toolchain::HostPlatform {
                        goos: "linux",
                        goarch: "amd64",
                    })
                    .parse(
                        ParseRequest {
                            request_id: "t".to_string(),
                            target_spec: Arc::new(s),
                        },
                        token,
                    )
                    .await
                    .unwrap()
                    .target_def
            }
        };
        let plain = parse(spec(false)).await;
        let with = parse(spec(true)).await;
        assert_ne!(plain.hash, with.hash);
        assert!(plain.def_de::<GoLintDef>().toolchain.is_none());
        let refs = |d: &TargetDef| -> Vec<(String, bool)> {
            d.inputs
                .iter()
                .map(|i| (i.r#ref.r#ref.format(), i.hashed))
                .collect()
        };
        let with_refs = refs(&with);
        for want in [go_mod.format(), rules.format()] {
            assert!(
                with_refs.contains(&(want.clone(), true)),
                "{want} is a hashed input: {with_refs:?}"
            );
            assert!(!refs(&plain).iter().any(|(r, _)| *r == want), "{want}");
        }
        assert!(
            with.inputs
                .iter()
                .any(|i| i.mode == hplugin::driver::targetdef::InputMode::Tool && i.hashed),
            "the toolchain is a hashed tool input"
        );

        let mut no_go_mod = spec(true);
        if let Some(Value::Map(deps)) = no_go_mod.config.get_mut("deps") {
            deps.remove(GO_MOD_GROUP);
        }
        let err = GoLintDriver::new()
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(no_go_mod),
                },
                &token,
            )
            .await
            .err()
            .expect("gotool without go.mod is refused");
        assert!(err.to_string().contains(GO_MOD_GROUP), "{err}");
    }

    /// A lint that stages its toolchain, with `more` in its config.
    async fn parse_with(more: Vec<(String, Value)>) -> anyhow::Result<TargetDef> {
        let mut s = spec(&[], &[]);
        let go_mod = Value::List(vec![Value::String("//:go_mod".to_string())]);
        match s.config.get_mut("deps") {
            Some(Value::Map(deps)) => deps.insert(GO_MOD_GROUP.to_string(), go_mod),
            deps => panic!("a lint has dep groups: {deps:?}"),
        };
        s.config.extend(more);
        let req = ParseRequest {
            request_id: "t".to_string(),
            target_spec: Arc::new(s),
        };
        let ct = hcore::hasync::StdCancellationToken::new();
        Ok(GoLintDriver::new().parse(req, &ct).await?.target_def)
    }

    #[tokio::test]
    async fn lint_hashes_whether_it_reads_a_probe_not_the_reference() {
        use crate::plugingo::toolchain_probe::tests::assert_hashes_whether_it_reads_a_probe;
        assert_hashes_whether_it_reads_a_probe("gotool", parse_with).await;
    }

    #[tokio::test]
    async fn lint_refuses_the_probe_of_another_toolchain_or_runner() {
        use crate::plugingo::toolchain_probe::tests::assert_refuses_another_probe;
        assert_refuses_another_probe("gotool", parse_with).await;
    }

    /// heph-govet gets the def's coordinates and the sandbox root as its
    /// `-heph-*` flags, and no `-json`; the cfg path comes last.
    #[test]
    fn govet_args_pass_the_def_coordinates() {
        let args = govet_args(
            &lint_def(),
            std::path::Path::new("/sb/ws"),
            std::path::Path::new("/sb/ws/p/unitchecker.cfg"),
            None,
        );
        let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            vec![
                "-heph-root=/sb/ws",
                "-heph-variant=test",
                "-heph-goos=darwin",
                "-heph-goarch=arm64",
                "-heph-cgo-enabled=0",
                "-heph-goexperiment=aliastypeparams,synctest",
                "-heph-module-dir=/sb/ws/m",
                "/sb/ws/p/unitchecker.cfg",
            ]
        );
        let cgo = GoLintDef {
            cgo_enabled: true,
            ..lint_def()
        };
        let args = govet_args(
            &cgo,
            std::path::Path::new("/r"),
            std::path::Path::new("c"),
            None,
        );
        assert!(args.iter().any(|a| a == "-heph-cgo-enabled=1"));

        // go.mod's `toolchain` line goes as written, before the cfg; without
        // one there is no flag (heph-govet refuses an empty value).
        let toolchain = GoLintDef {
            run_go: "go1.22.5".into(),
            ..lint_def()
        };
        let args = govet_args(
            &toolchain,
            std::path::Path::new("/r"),
            std::path::Path::new("c"),
            None,
        );
        let tail: Vec<&str> = args[args.len() - 3..]
            .iter()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert_eq!(
            tail,
            vec!["-heph-run-go=go1.22.5", "-heph-module-dir=/r/m", "c"]
        );
    }

    /// Every unit passes the module root as `-heph-module-dir`, a config that
    /// stages no toolchain included (a goheader-only one): heph-govet's
    /// working directory never depends on D15's trigger list. A module at the
    /// workspace root is the sandbox root itself.
    #[tokio::test]
    async fn govet_args_pass_the_module_dir_without_a_staged_toolchain() {
        let spec = |module_dir: &str| {
            build_lint_spec(LintParams {
                addr: addr("_lint-analyze"),
                import_path: "example.com/m/p",
                module_path: "example.com/m",
                module_dir,
                variant: LintVariant::Plain,
                factors: &factors(),
                go_version: V,
                module: None,
                run_go: None,
                transitive_libs: &[],
                facts_libs: &[],
                src_addrs: &[],
                govet_addr: &govet(),
                config_addr: None,
                toolchain: None,
                named_files: &[],
            })
        };
        let token = hcore::hasync::StdCancellationToken::new();
        for (module_dir, want) in [
            ("sub/m", "-heph-module-dir=/sb/ws/sub/m"),
            ("", "-heph-module-dir=/sb/ws"),
        ] {
            let parsed = GoLintDriver::new()
                .parse(
                    ParseRequest {
                        request_id: "t".to_string(),
                        target_spec: Arc::new(spec(module_dir)),
                    },
                    &token,
                )
                .await
                .unwrap();
            let def = parsed.target_def.def_de::<GoLintDef>();
            assert!(def.toolchain.is_none(), "no D15 staging");
            let args = govet_args(
                def,
                std::path::Path::new("/sb/ws"),
                std::path::Path::new("c"),
                None,
            );
            let flags: Vec<&str> = args
                .iter()
                .filter_map(|a| a.to_str())
                .filter(|a| a.starts_with("-heph-module-dir="))
                .collect();
            assert_eq!(flags, vec![want], "module_dir {module_dir:?}");
        }
    }

    /// The cfg carries `ModulePath`, so musttag, gci and gomoddirectives read
    /// the module from the def instead of asking `go` (A9).
    #[test]
    fn unitchecker_cfg_carries_the_module_path() {
        let cfg = UnitcheckerConfig {
            compiler: "gc".into(),
            dir: "/d".into(),
            import_path: "example.com/m/p".into(),
            module_path: "example.com/m".into(),
            go_version: "go1.26".into(),
            go_files: vec![],
            non_go_files: vec![],
            ignored_files: vec![],
            import_map: BTreeMap::new(),
            package_file: BTreeMap::new(),
            standard: BTreeMap::new(),
            package_vetx: BTreeMap::new(),
            vetx_only: false,
            vetx_output: String::new(),
            succeed_on_typecheck_failure: false,
        };
        let v = serde_json::to_value(&cfg).unwrap();
        assert_eq!(v["ModulePath"], "example.com/m");
    }

    fn hash_of(def: &GoLintDef) -> Vec<u8> {
        def_hash("go_lint", &addr("_lint-analyze"), def)
    }

    /// The module path, CGO_ENABLED and the variant change findings, so each
    /// moves the def hash; GOOS/GOARCH and GOEXPERIMENT already did (A9).
    #[test]
    fn lint_def_hash_moves_with_what_changes_findings() {
        let base = hash_of(&lint_def());
        let moved = [
            GoLintDef {
                module_path: "example.com/other".into(),
                ..lint_def()
            },
            GoLintDef {
                cgo_enabled: true,
                ..lint_def()
            },
            GoLintDef {
                variant: LintVariant::Plain,
                ..lint_def()
            },
            GoLintDef {
                goos: "linux".into(),
                ..lint_def()
            },
            GoLintDef {
                goarch: "amd64".into(),
                ..lint_def()
            },
            GoLintDef {
                goexperiment: vec![],
                ..lint_def()
            },
            GoLintDef {
                run_go: "go1.22.5".into(),
                ..lint_def()
            },
            GoLintDef {
                module_dir: "other".into(),
                ..lint_def()
            },
        ];
        for (i, def) in moved.iter().enumerate() {
            assert_ne!(hash_of(def), base, "case {i} must move the def hash");
        }
        assert_eq!(hash_of(&lint_def()), base, "the hash is stable");
    }

    /// The gate's and the fixer's def hashes as `parse` computes them, for
    /// reports over the same analyze targets paired with `builds`.
    async fn consumer_hashes(builds: [&str; 2]) -> (Vec<u8>, Vec<u8>) {
        let reports: Vec<ReportDep> = builds
            .iter()
            .zip(["host", "win"])
            .map(|(b, v)| ReportDep {
                build: (*b).to_string(),
                ..report_dep("", BTreeMap::from([("v".to_string(), v.to_string())]))
            })
            .collect();
        let token = hcore::hasync::StdCancellationToken::new();
        let parse = |spec: TargetSpec| ParseRequest {
            request_id: "t".to_string(),
            target_spec: Arc::new(spec),
        };
        let gate = GoLintGateDriver
            .parse(
                parse(build_lint_gate_spec(addr("lint-check"), &reports, None)),
                &token,
            )
            .await
            .unwrap();
        let fix = GoLintFixDriver::new()
            .parse(
                parse(build_lint_fix_spec(
                    addr("lint"),
                    &reports,
                    &["//mylib:a.go".to_string()],
                    &["a.go".to_string()],
                    None,
                )),
                &token,
            )
            .await
            .unwrap();
        (gate.target_def.hash, fix.target_def.hash)
    }

    /// The gate's and the fixer's def hashes move with their `report_builds`
    /// (the same reports paired with other builds count differently, A3) and
    /// with their format version (a new report format must not reuse a cached
    /// result).
    #[tokio::test]
    async fn gate_and_fix_def_hashes_move_with_report_builds_and_format_version() {
        let (gate, fix) = consumer_hashes(["b1", "b2"]).await;
        let (gate_rebuilt, fix_rebuilt) = consumer_hashes(["b1", "b1"]).await;
        assert_ne!(gate, gate_rebuilt, "the gate's hash ignores report_builds");
        assert_ne!(fix, fix_rebuilt, "the fixer's hash ignores report_builds");
        assert_eq!(
            consumer_hashes(["b1", "b2"]).await,
            (gate.clone(), fix.clone()),
            "the hashes are stable"
        );

        let builds = ["b1".to_string(), "b2".to_string()];
        for (driver, target, version, parsed) in [
            (
                "go_lint_gate",
                "lint-check",
                GO_LINT_GATE_FORMAT_VERSION,
                &gate,
            ),
            ("go_lint_fix", "lint", GO_LINT_FIX_FORMAT_VERSION, &fix),
        ] {
            let at = |v| report_consumer_hash(driver, &addr(target), v, &builds);
            assert_eq!(
                &at(version),
                parsed,
                "{driver}: parse hashes its format version and report_builds"
            );
            assert_ne!(
                at(version + 1),
                at(version),
                "{driver}: the format version moves the hash"
            );
        }
    }

    /// The provider-built spec carries the module path, the variant and
    /// CGO_ENABLED, and `parse` puts them on the def.
    #[tokio::test]
    async fn lint_spec_carries_module_path_variant_and_cgo() {
        let race = Factors {
            race: true,
            ..factors()
        };
        let s = build_lint_spec(LintParams {
            addr: addr("_lint-analyze"),
            import_path: "example.com/mylib",
            module_path: "example.com",
            module_dir: "",
            variant: LintVariant::Xtest,
            factors: &race,
            go_version: V,
            module: None,
            run_go: Some("go1.22.5"),
            transitive_libs: &[],
            facts_libs: &[],
            src_addrs: &[],
            govet_addr: &govet(),
            config_addr: None,
            toolchain: None,
            named_files: &[],
        });
        let token = hcore::hasync::StdCancellationToken::new();
        let parsed = GoLintDriver::new()
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(s),
                },
                &token,
            )
            .await
            .unwrap();
        let def = parsed.target_def.def_de::<GoLintDef>();
        assert_eq!(def.module_path, "example.com");
        assert_eq!(def.variant, LintVariant::Xtest);
        assert!(def.cgo_enabled, "a linux race build enables cgo");
        assert_eq!(
            def.run_go, "go1.22.5",
            "go.mod's toolchain line, as written"
        );
    }

    /// A report dep of the plain unit `_lint-analyze` in build `build`.
    fn report_dep(build: &str, args: BTreeMap<String, String>) -> ReportDep {
        ReportDep {
            analyze: Addr::new(PkgBuf::from("mylib"), "_lint-analyze".to_string(), args),
            build: build.to_string(),
        }
    }

    #[test]
    fn gate_spec_driver_and_report_dep() {
        let analyze = report_dep("", Default::default());
        let s = build_lint_gate_spec(addr("lint-check"), std::slice::from_ref(&analyze), None);
        assert_eq!(s.driver, "go.lint_gate");
        let deps = match s.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("deps not a map"),
        };
        let report = match deps.get("report").unwrap() {
            Value::List(l) => l,
            _ => panic!("report not a list"),
        };
        match &report[0] {
            Value::String(s) => assert!(
                s.contains(":_lint-analyze") && s.ends_with("|report"),
                "gate must depend on the analyze target's report output: {s}"
            ),
            _ => panic!("not a string"),
        }
    }

    #[tokio::test]
    async fn gate_and_fix_take_golangci_config_as_hash_only_dep() {
        let analyze = report_dep("", Default::default());
        let cfg = Addr::new(PkgBuf::from(""), "file".to_string(), Default::default());

        let gate = build_lint_gate_spec(
            addr("lint-check"),
            std::slice::from_ref(&analyze),
            Some(&cfg),
        );
        assert!(
            deps_map(&gate).contains_key("config"),
            "gate must depend on the golangci config so a config change re-keys it"
        );
        // Without a config addr, no config dep (keeps the no-config path clean).
        let gate_none =
            build_lint_gate_spec(addr("lint-check"), std::slice::from_ref(&analyze), None);
        assert!(!deps_map(&gate_none).contains_key("config"));

        let fix = build_lint_fix_spec(
            addr("lint"),
            std::slice::from_ref(&analyze),
            &["//mylib:a.go".to_string()],
            &["a.go".to_string()],
            Some(&cfg),
        );
        assert!(deps_map(&fix).contains_key("config"));

        // parse() marks the `config` group hash-only (runtime:false): it re-keys
        // the target but is never staged (the gate never reads the file).
        let token = hcore::hasync::StdCancellationToken::new();
        let parsed = GoLintGateDriver
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(gate),
                },
                &token,
            )
            .await
            .unwrap();
        let cfg_input = parsed
            .target_def
            .inputs
            .iter()
            .find(|i| i.origin_id == dep_origin("config"))
            .expect("config input present");
        assert!(cfg_input.hashed, "config must contribute to the hash");
        assert!(!cfg_input.runtime, "config must not be staged (hash-only)");
    }

    // ---- fix ----

    /// A finding of `linter` in `a.go` with `fixes` as its suggested fixes.
    fn fix_report(fixes: serde_json::Value) -> LintReport {
        let mut f = finding("staticcheck", "mylib/a.go", 3, "S1002");
        f["suggested_fixes"] = fixes;
        parse_report(&report_of(
            serde_json::json!({"example.com/mylib": {"staticcheck": [f]}}),
        ))
        .unwrap()
    }

    // The report's byte offsets index the file the analyzer parsed; edits are
    // keyed by basename because the report's `filename` is workspace-relative.
    // Here `s1002` rewrites `if b == true` → `if b`.
    #[test]
    fn fix_extracts_edits_by_basename() {
        let edits = report_edits(&fix_report(
            serde_json::json!([{"message": "remove", "edits": [
            {"filename": "mylib/a.go", "start": 5, "end": 14, "new": "b"}]}]),
        ));
        let a = edits.get("a.go").expect("keyed by basename");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].start, 5);
        assert_eq!(a[0].end, 14);
        assert_eq!(a[0].new, "b");
    }

    /// D26: golangci-lint keeps one finding per file from a formatter linter,
    /// except under `--fix`. heph-govet marks the rest `fix_only`: the gate
    /// neither counts nor shows them, the fixer applies them.
    #[test]
    fn fix_only_findings_are_fixed_but_not_gated() {
        let with_fix = |line: u64, start: usize, fix_only: bool| {
            let mut f = finding(
                "gofmt",
                "mylib/a.go",
                line,
                "File is not properly formatted",
            );
            f["suggested_fixes"] = serde_json::json!([{"message": "", "edits": [
                {"filename": "mylib/a.go", "start": start, "end": start + 1, "new": "x"}]}]);
            if fix_only {
                f["fix_only"] = serde_json::json!(true);
            }
            f
        };
        let json = report_of(serde_json::json!({"example.com/mylib": {"gofmt": [
            with_fix(3, 10, false), with_fix(8, 40, true), with_fix(12, 70, true),
        ]}}));

        let g = gate_of(&[("", json.clone())]);
        assert_eq!(g.total, 1, "only the capped-in finding fails the gate");
        assert_eq!(
            g.shown,
            vec!["mylib/a.go:3:1: File is not properly formatted (gofmt)".to_string()]
        );
        assert!(g.hidden.is_empty(), "a fix_only finding is no cap's: {g:?}");

        let edits = report_edits(&parse_report(&json).unwrap());
        let starts: Vec<usize> = edits["a.go"].iter().map(|e| e.start).collect();
        assert_eq!(starts, vec![10, 40, 70], "the fixer applies every hunk");

        // A report of fix_only findings alone passes the gate.
        let only = report_of(serde_json::json!({"example.com/mylib": {"gofmt": [
            with_fix(8, 40, true),
        ]}}));
        assert_eq!(gate_of(&[("", only)]).message("p"), None);
    }

    #[test]
    fn fix_ignores_diagnostics_without_suggested_fixes() {
        assert!(report_edits(&fix_report(serde_json::json!([]))).is_empty());
    }

    #[test]
    fn fix_takes_only_the_first_suggested_fix() {
        // Two alternative fixes for one diagnostic: only the first applies.
        let edits = report_edits(&fix_report(serde_json::json!([
            {"message": "one", "edits": [{"filename": "a.go", "start": 0, "end": 1, "new": "A"}]},
            {"message": "two", "edits": [{"filename": "a.go", "start": 2, "end": 3, "new": "B"}]}
        ])));
        let a = edits.get("a.go").unwrap();
        assert_eq!(a.len(), 1, "only the first fix's edits are taken");
        assert_eq!(a[0].new, "A");
    }

    /// Every variant's `_lint-analyze` sits in the *same package* and names its
    /// output `lint-report.json`. Staged into one root they would all claim the
    /// same sandbox path and `detect_output_collisions` would reject the target
    /// ("lint-report.json is produced by two different targets"), so each report
    /// input must carry its own `unpack_root`.
    #[tokio::test]
    async fn per_variant_reports_get_distinct_unpack_roots() {
        let analyze: Vec<ReportDep> = ["host", "win"]
            .iter()
            .map(|v| {
                report_dep(
                    v,
                    BTreeMap::from([
                        ("v".to_string(), (*v).to_string()),
                        ("vp".to_string(), String::new()),
                    ]),
                )
            })
            .collect();
        let token = hcore::hasync::StdCancellationToken::new();

        let gate = GoLintGateDriver
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(build_lint_gate_spec(addr("lint-check"), &analyze, None)),
                },
                &token,
            )
            .await
            .unwrap();
        let fix = GoLintFixDriver::new()
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(build_lint_fix_spec(
                        addr("lint"),
                        &analyze,
                        &["//mylib:a.go".to_string()],
                        &["a.go".to_string()],
                        None,
                    )),
                },
                &token,
            )
            .await
            .unwrap();

        let reports = [0, 1].map(|i| ordered_dep_origin("report", i));
        for (what, def) in [("gate", &gate.target_def), ("fix", &fix.target_def)] {
            let roots: Vec<&String> = def
                .inputs
                .iter()
                .filter(|i| reports.contains(&i.origin_id))
                .map(|i| {
                    i.annotations
                        .get("unpack_root")
                        .unwrap_or_else(|| panic!("{what}: report input has no unpack_root"))
                })
                .collect();
            assert_eq!(roots.len(), 2, "{what}: one input per variant report");
            assert_ne!(
                roots[0], roots[1],
                "{what}: two same-package reports must not share an unpack root"
            );
        }

        // The fixer's sources stay at the workspace root — they are its
        // `codegen = in_place` outputs and must land where the tree expects them.
        assert!(
            fix.target_def
                .inputs
                .iter()
                .filter(|i| i.origin_id == dep_origin(""))
                .all(|i| !i.annotations.contains_key("unpack_root")),
            "fixer sources must not be relocated"
        );
    }

    // The gate is the union across variants: a finding only one variant's build
    // constraints expose still fails, and a finding every variant reports is
    // listed once, not N times.
    #[test]
    fn gate_unions_and_dedupes_findings_across_variants() {
        let shared = report_of(serde_json::json!({"m": {"govet": [
            finding("govet", "a.go", 1, "shared")]}}));
        let win_only = report_of(serde_json::json!({"m": {"govet": [
            finding("govet", "a.go", 1, "shared"),
            finding("govet", "only_windows.go", 2, "windows only"),
        ]}}));
        let g = gate_of(&[("host", shared), ("win", win_only)]);
        assert_eq!(g.total, 2, "shared finding deduped: {g:?}");
        assert!(
            g.shown.iter().any(|f| f.contains("only_windows.go")),
            "a finding from one variant alone must still fail the gate: {g:?}"
        );
    }

    // D15: gomoddirectives and gomodguard report a go.mod finding from every
    // unit they run on (the test and xtest units here, in two build variants);
    // golangci-lint lists it once, and so does the gate.
    #[test]
    fn gate_lists_a_go_mod_finding_once_across_units() {
        let unit = |variant: &str, pkg: &str| {
            v2_report(
                variant,
                true,
                50,
                3,
                serde_json::json!({pkg: {
                    "gomoddirectives": [finding("gomoddirectives", "go.mod", 5, "replacement are not allowed: example.com/x")],
                }}),
            )
        };
        let g = gate_of(&[
            ("linux", unit("test", "m")),
            ("linux", unit("xtest", "m_test")),
            ("darwin", unit("test", "m")),
            ("darwin", unit("xtest", "m_test")),
        ]);
        assert_eq!(g.total, 1, "{g:?}");
        assert_eq!(
            g.shown,
            vec!["go.mod:5:1: replacement are not allowed: example.com/x (gomoddirectives)"]
        );
    }

    /// A report with one suggested fix over `[start, end)` of `a.go`.
    fn one_fix_report(start: usize, end: usize, new: &str) -> LintReport {
        fix_report(serde_json::json!([{"message": "f", "edits": [
            {"filename": "a.go", "start": start, "end": end, "new": new}]}]))
    }

    // Every variant that compiles a file reports the same diagnostic on it, so
    // merging N reports must not apply the same rewrite N times.
    #[test]
    fn merge_dedupes_the_same_edit_seen_by_several_variants() {
        let reports = vec![
            one_fix_report(0, 5, "A"),
            one_fix_report(0, 5, "A"),
            one_fix_report(0, 5, "A"),
        ];
        let merged = merge_report_edits(&reports).unwrap();
        let a = merged.get("a.go").expect("keyed by basename");
        assert_eq!(
            a.len(),
            1,
            "identical cross-variant edits collapse: {}",
            a.len()
        );
        assert_eq!(a[0].new, "A");
    }

    // Edits from different variants that don't touch each other all apply.
    #[test]
    fn merge_keeps_disjoint_edits_from_different_variants() {
        let merged =
            merge_report_edits(&[one_fix_report(0, 2, "A"), one_fix_report(4, 6, "B")]).unwrap();
        assert_eq!(merged.get("a.go").unwrap().len(), 2);
    }

    // Two variants proposing different rewrites of the same bytes is a real
    // ambiguity — nothing here can pick a winner, so it must fail rather than
    // apply whichever report was staged first.
    #[test]
    fn merge_fails_when_variants_disagree_on_a_rewrite() {
        let err = merge_report_edits(&[one_fix_report(0, 5, "A"), one_fix_report(3, 8, "B")])
            .expect_err("overlapping, differing edits must not silently resolve");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("disagree") && msg.contains("a.go"),
            "error must name the file and the disagreement: {msg}"
        );
    }

    // Same span, different replacement — the overlap test alone misses this for
    // zero-length insertions, so it is checked explicitly.
    #[test]
    fn merge_fails_on_conflicting_insertions_at_one_offset() {
        let err = merge_report_edits(&[one_fix_report(3, 3, "A"), one_fix_report(3, 3, "B")])
            .expect_err("two different insertions at one offset must not silently resolve");
        assert!(format!("{err:#}").contains("disagree"));
    }

    // Within ONE report, overlapping edits stay go/analysis' problem:
    // `apply_edits` drops the later one (earliest wins). Merging must not turn
    // that long-standing behavior into a hard failure.
    #[test]
    fn merge_leaves_intra_report_overlaps_to_apply_edits() {
        let with_fix = |line: u64, start: usize, end: usize, new: &str| {
            let mut f = finding("l", "a.go", line, "x");
            f["suggested_fixes"] = serde_json::json!([{"message": "f", "edits": [
                {"filename": "a.go", "start": start, "end": end, "new": new}]}]);
            f
        };
        let json = report_of(serde_json::json!({"m": {"l": [
            with_fix(1, 0, 5, "A"),
            with_fix(2, 3, 8, "B"),
        ]}}));
        let merged = merge_report_edits(&[parse_report(&json).unwrap()]).unwrap();
        let mut a = merged.into_values().next().unwrap();
        assert_eq!(a.len(), 2, "both kept; apply_edits arbitrates");
        assert_eq!(
            apply_edits(b"0123456789", &mut a).unwrap(),
            b"A56789",
            "earliest edit wins, the overlapping one is dropped"
        );
    }

    #[test]
    fn apply_edits_splices_in_offset_order() {
        let src = b"hello world";
        let mut edits = vec![
            FixEdit {
                start: 6,
                end: 11,
                new: "rust".into(),
            },
            FixEdit {
                start: 0,
                end: 5,
                new: "bye".into(),
            },
        ];
        assert_eq!(apply_edits(src, &mut edits).unwrap(), b"bye rust");
    }

    #[test]
    fn apply_edits_drops_overlapping_keeping_earliest() {
        let src = b"abcdef";
        // Second edit [1,4) overlaps the first [0,3): the earliest wins, second dropped.
        let mut edits = vec![
            FixEdit {
                start: 0,
                end: 3,
                new: "X".into(),
            },
            FixEdit {
                start: 1,
                end: 4,
                new: "Y".into(),
            },
        ];
        assert_eq!(apply_edits(src, &mut edits).unwrap(), b"Xdef");
    }

    #[test]
    fn apply_edits_drops_out_of_range() {
        let src = b"abc";
        let mut edits = vec![FixEdit {
            start: 2,
            end: 99,
            new: "Z".into(),
        }];
        assert!(apply_edits(src, &mut edits).is_none());
    }

    #[test]
    fn apply_edits_none_when_empty() {
        assert!(apply_edits(b"abc", &mut []).is_none());
    }

    #[test]
    fn apply_edits_pure_insertion() {
        // Zero-width edit (start == end) inserts without deleting.
        let src = b"ac";
        let mut edits = vec![FixEdit {
            start: 1,
            end: 1,
            new: "b".into(),
        }];
        assert_eq!(apply_edits(src, &mut edits).unwrap(), b"abc");
    }

    #[test]
    fn fix_spec_driver_deps_and_in_place_outputs() {
        let analyze = report_dep("", Default::default());
        let s = build_lint_fix_spec(
            addr("lint"),
            std::slice::from_ref(&analyze),
            &["//mylib:a.go".to_string()],
            &["a.go".to_string()],
            None,
        );
        assert_eq!(s.driver, "go.lint_fix");

        // Depends on `_lint-analyze`'s report + the sources (default group).
        let deps = match s.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("deps not a map"),
        };
        match deps.get("report").unwrap() {
            Value::List(l) => match &l[0] {
                Value::String(v) => {
                    assert!(
                        v.contains(":_lint-analyze") && v.ends_with("|report"),
                        "report dep: {v}"
                    );
                }
                _ => panic!("report not string"),
            },
            _ => panic!("report not list"),
        }
        match deps.get("").unwrap() {
            Value::List(l) => assert_eq!(l, &vec![Value::String("//mylib:a.go".to_string())]),
            _ => panic!("sources not list"),
        }

        // Declares the `.go` files as outputs.
        match s.config.get("out").unwrap() {
            Value::Map(m) => match m.get("src").unwrap() {
                Value::List(l) => assert_eq!(l, &vec![Value::String("a.go".to_string())]),
                _ => panic!("src not list"),
            },
            _ => panic!("out not map"),
        }
    }

    // The crux of the feature: parse() must mark the rewritten sources as
    // `codegen=in_place` (pkg-prefixed) so the engine writes them back over the
    // tracked source files.
    #[tokio::test]
    async fn fix_parse_declares_in_place_pkg_relative_outputs() {
        let analyze = report_dep("", Default::default());
        let spec = build_lint_fix_spec(
            addr("lint"),
            std::slice::from_ref(&analyze),
            &["//mylib:a.go".to_string()],
            &["a.go".to_string()],
            None,
        );
        let req = ParseRequest {
            request_id: "t".to_string(),
            target_spec: Arc::new(spec),
        };
        let token = hcore::hasync::StdCancellationToken::new();
        let resp = GoLintFixDriver::new().parse(req, &token).await.unwrap();
        let out = &resp.target_def.outputs;
        let path = out
            .iter()
            .flat_map(|o| &o.paths)
            .next()
            .expect("one output path");
        assert_eq!(
            path.codegen_tree,
            CodegenMode::InPlace {
                write_on_failure: true
            }
        );
        assert!(path.collect);
        match &path.content {
            Content::FilePath(p) => assert_eq!(p, "mylib/a.go", "output is pkg-relative"),
            other => panic!("expected FilePath, got {other}"),
        }
    }

    /// The gate and the fixer consume the same reports and the same config the
    /// same way: each report under its own unpack root, the config hash-only.
    /// The fixer only adds its sources (the `""` group).
    #[tokio::test]
    async fn gate_and_fix_declare_the_same_report_and_config_inputs() {
        let analyze = [
            ReportDep {
                analyze: addr("_lint-analyze_a"),
                build: "a".into(),
            },
            ReportDep {
                analyze: addr("_lint-analyze_b"),
                build: "b".into(),
            },
        ];
        let cfg = addr(".golangci.yml");
        let token = hcore::hasync::StdCancellationToken::new();
        let parse = |spec: TargetSpec| ParseRequest {
            request_id: "t".to_string(),
            target_spec: Arc::new(spec),
        };
        let gate = GoLintGateDriver::new()
            .parse(
                parse(build_lint_gate_spec(
                    addr("lint-check"),
                    &analyze,
                    Some(&cfg),
                )),
                &token,
            )
            .await
            .expect("parse gate")
            .target_def
            .inputs;
        let fix = GoLintFixDriver::new()
            .parse(
                parse(build_lint_fix_spec(
                    addr("lint"),
                    &analyze,
                    &["//mylib:a.go".to_string()],
                    &["a.go".to_string()],
                    Some(&cfg),
                )),
                &token,
            )
            .await
            .expect("parse fix")
            .target_def
            .inputs;

        // `Input` is neither `PartialEq` nor `Debug`: compare what the engine sees.
        let json = |inputs: Vec<&hplugin::driver::targetdef::Input>| {
            serde_json::to_value(inputs).expect("serialize inputs")
        };
        let fix_without_sources = fix
            .iter()
            .filter(|i| i.origin_id != dep_origin(""))
            .collect();
        assert_eq!(json(gate.iter().collect()), json(fix_without_sources));

        let shape: Vec<_> = gate
            .iter()
            .map(|i| {
                (
                    i.origin_id.as_str(),
                    i.annotations.get("unpack_root").map(String::as_str),
                    i.runtime,
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("dep|config", None, false),
                ("ordered_dep|0|report", Some("lint_report_0"), true),
                ("ordered_dep|1|report", Some("lint_report_1"), true),
            ]
        );
    }
}
