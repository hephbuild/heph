//! `go.lint_std_facts`: the standard library's facts, in one target.
//!
//! An analysis unit that imports a standard package reads that package's
//! facts. This driver writes the facts of every package in `go list std` in
//! one heph-govet run (`-std-facts`), into `std-facts/<import path>.facts`. A
//! consumer stages the directory once, read-only, and reads the files it needs
//! (see `driver_lint::unit_imports`). One target per standard package costs too
//! much: each has its own `build_lib` dep chain, so an importer of `net/http`
//! pulls in 560 extra targets.
//!
//! The run lists std with the staged toolchain's own `go list`, under the
//! pinned environment every Go action uses. So the file selection follows the
//! release and tool tags of the toolchain, not those of heph-govet. The
//! listing is a run-local file and not an input, because its paths are the
//! sandbox's. The facts bytes hold no GOROOT or sandbox path (heph-govet names
//! a file `$GOROOT/src/...`).
//!
//! The key holds:
//!
//! - the coordinates (`goos`, `goarch`, `goexperiment`);
//! - the toolchain: its version, or which other kind it is, and whether a
//!   probe is read. Its content is in the key through the tool input's hashout;
//! - heph-govet, as a hashed input.
//!
//! Nothing of a consumer reaches the key: no config, no import list, no build
//! tags. `go install std` compiles std without the variant's tags too. There
//! is no target under race, because a race build has no lint (see
//! `provider::is_lint_unit_name`).

use crate::plugingo::deps::{DepGroups, DepShape, dep_inputs};
use crate::plugingo::driver_lint::{
    GOVET_TOOL_GROUP, ImportFactsError, ImportFactsProblem, exec_govet, single_staged_path,
};
use crate::plugingo::driver_lint_facts::LINT_FACTS_TARGET;
use crate::plugingo::parse_util::{def_hash, pkg_path};
use crate::plugingo::tool_log::{ProcessGroup, ToolLog, echo_failure, run_captured};
use anyhow::Context;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hdriver_support::run_log::Streams;
use hmodel::htaddr::Addr;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{CacheConfig, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse, TargetAddr,
};
use hplugin::htspec::Spec;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// The driver's registered name.
pub(crate) const DRIVER_LINT_STD_FACTS: &str = "go.lint_std_facts";

/// The output directory, relative to the std package (`@heph/go/std`).
pub(crate) const STD_FACTS_DIR: &str = "std-facts";

/// The output group a consumer selects.
const STD_FACTS_OUTPUT: &str = "facts";

/// The dep group a consumer stages the std facts target in: once, read-only,
/// as a tree (not per file).
pub(crate) const STD_FACTS_GROUP: &str = "std_facts";

/// The std facts target for a standard package's archive address (its args
/// carry the variant).
pub(crate) fn std_facts_addr(args: BTreeMap<String, String>) -> Addr {
    Addr::new(
        hmodel::htpkg::PkgBuf::from(crate::plugingo::target_std::STD_PKG),
        LINT_FACTS_TARGET.to_string(),
        args,
    )
}

/// Whether `addr` is a std facts target (of any variant).
pub(crate) fn is_std_facts_addr(addr: &Addr) -> bool {
    addr.package.as_str() == crate::plugingo::target_std::STD_PKG && addr.name == LINT_FACTS_TARGET
}

/// Where a consumer finds `import_path`'s facts once the std facts target is
/// staged: the std package's output dir, under the sandbox workspace root.
pub(crate) fn staged_std_facts_path(
    ws_root: &std::path::Path,
    import_path: &str,
) -> std::path::PathBuf {
    ws_root
        .join(crate::plugingo::target_std::STD_PKG)
        .join(STD_FACTS_DIR)
        .join(format!("{import_path}.facts"))
}

pub struct GoLintStdFactsDriver {
    /// Default exec runner for `go list` and heph-govet, from the plugin's
    /// `runner:` option. See [`crate::plugingo::runner`].
    default_runner: Option<String>,
    /// The platform the pinned SDK runs on (its address's `os`/`arch`).
    host: crate::plugingo::toolchain::HostPlatform,
}

impl GoLintStdFactsDriver {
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
    #[must_use]
    pub fn with_default_runner(mut self, runner: Option<String>) -> Self {
        self.default_runner = runner;
        self
    }
}

impl Default for GoLintStdFactsDriver {
    fn default() -> Self {
        Self::new()
    }
}

/// Config for a `go.lint_std_facts` target (generated by the Go provider).
#[derive(Spec)]
struct GoLintStdFactsSpec {
    /// Target GOOS.
    #[spec(required)]
    goos: String,
    /// Target GOARCH.
    #[spec(required)]
    goarch: String,
    /// Variant `GOEXPERIMENT` values (sorted).
    goexperiment: Vec<String>,
    /// The Go toolchain selector (a version, `host`, or a target address).
    #[spec(required)]
    go_version: String,
    /// A launcher toolchain's probe record. Absent for the pinned SDK.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    toolchain_probe: Option<Deferred<String>>,
    /// Dependencies: the `govet_tool` group only.
    deps: HashMap<String, Vec<String>>,
    /// Exec runner `go list` and heph-govet run under (see `go.lint`'s).
    runner: String,
    /// Resource reservation. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct GoLintStdFactsDef {
    goos: String,
    goarch: String,
    goexperiment: Vec<String>,
    go_version: String,
    /// Only whether it is set reaches the hash.
    toolchain_probe: Option<Deferred<String>>,
    /// Absent from `Hash`: see `plugingo::runner`.
    runner: Option<TargetAddr>,
    /// Absent from `Hash`: see [`DepGroups`].
    #[serde(default)]
    deps: DepGroups,
}

/// Bump to invalidate every cached `go.lint_std_facts` result when the run
/// changes in a way the inputs do not capture.
/// 2: no `race` (no target under race).
/// 3: no address of the toolchain in the hash.
const GO_LINT_STD_FACTS_FORMAT_VERSION: u32 = 3;

impl Hash for GoLintStdFactsDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Every field by name, so a new one is hashed or says why not.
        let Self {
            goos,
            goarch,
            goexperiment,
            go_version,
            toolchain_probe,
            // Hashed inputs.
            runner: _,
            deps: _,
        } = self;
        GO_LINT_STD_FACTS_FORMAT_VERSION.hash(state);
        goos.hash(state);
        goarch.hash(state);
        goexperiment.hash(state);
        // The toolchain's content reaches the key through its tool input's
        // hashout. Never the probe reference's text: it names the runner,
        // whose address is in no def hash.
        crate::plugingo::toolchain::hashed_gotool(go_version).hash(state);
        toolchain_probe.is_some().hash(state);
        // heph-govet arrives as a hashed input. No consumer config, imports
        // or build tags reach the key.
    }
}

#[async_trait]
impl ManagedDriver for GoLintStdFactsDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "lint_std_facts".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        GoLintStdFactsSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let pkg = req.target_spec.addr.package.clone();
        let spec = GoLintStdFactsSpec::from(&req.target_spec.config)
            .context("parse go.lint_std_facts config")?;
        if let Some(group) = spec.deps.keys().find(|g| g.as_str() != GOVET_TOOL_GROUP) {
            anyhow::bail!(
                "go.lint_std_facts: unexpected dep group {group:?}: the standard library's \
                 facts read only the toolchain and heph-govet"
            );
        }

        // heph-govet, per-file read-only as `go.lint` stages it.
        let (mut inputs, deps) = dep_inputs(&spec.deps, &pkg, &[], |_, _| {
            DepShape::staged(&[
                hplugin::driver::input_facts::READ_ONLY_ANNOTATION,
                hplugin::driver::input_facts::STAGE_PER_FILE_ANNOTATION,
            ])
        })?;
        inputs.push(crate::plugingo::toolchain::action_toolchain_input(
            &spec.go_version,
            self.host,
        )?);
        let (runner, runner_input) = super::runner::parse_runner_with_default(
            &spec.runner,
            self.default_runner.as_deref(),
            &pkg,
        )?;
        inputs.extend(runner_input);
        crate::plugingo::toolchain_probe::check_own_probe(
            spec.toolchain_probe.as_ref(),
            &spec.go_version,
            runner.as_ref(),
            &pkg,
        )?;

        let def = GoLintStdFactsDef {
            goos: spec.goos,
            goarch: spec.goarch,
            goexperiment: spec.goexperiment,
            go_version: spec.go_version,
            toolchain_probe: spec.toolchain_probe,
            runner,
            deps,
        };
        let hash = def_hash("go_lint_std_facts", &req.target_spec.addr, &def);
        let outputs = vec![Output {
            group: STD_FACTS_OUTPUT.to_string(),
            paths: vec![Path {
                content: Content::DirPath(pkg_path(pkg.as_str(), STD_FACTS_DIR)),
                codegen_tree: CodegenMode::None,
                collect: true,
            }],
        }];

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
        let res = run_inner(&mut req, ctoken).await;
        echo_failure(&mut req, res).await
    }
}

/// The go.mod `go list std` runs beside: a module of its own, so `go` never
/// walks up to the workspace's.
const STD_LIST_GO_MOD: &str = "module heph_std\n";

/// The `go list` that feeds heph-govet: every std package, with the fields
/// `-std-facts` reads.
const GO_LIST_ARGS: [&str; 4] = [
    "list",
    "-e",
    "-json=ImportPath,Dir,GoFiles,Imports,ImportMap,Error",
    "std",
];

/// heph-govet's arguments: `-std-facts` first, the coordinates `go list` ran
/// under, the listing and the output directory.
fn govet_args(
    def: &GoLintStdFactsDef,
    listing: &std::path::Path,
    out_dir: &std::path::Path,
) -> Vec<OsString> {
    let flag = |name: &str, value: &str| OsString::from(format!("-heph-{name}={value}"));
    vec![
        OsString::from("-std-facts"),
        flag("goos", &def.goos),
        flag("goarch", &def.goarch),
        flag("cgo-enabled", "0"),
        flag("goexperiment", &def.goexperiment.join(",")),
        OsString::from(listing.as_os_str()),
        OsString::from(out_dir.as_os_str()),
    ]
}

/// List std with the staged toolchain, then run heph-govet over the listing.
async fn run_inner(
    req: &mut ManagedRunRequest<'_, '_>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<()> {
    let def = req.request.target.def_de::<GoLintStdFactsDef>();
    let toolchain =
        crate::plugingo::toolchain::resolve_consumer_toolchain(req, def.toolchain_probe.as_ref());
    let pkg_dir = req.sandbox_pkg_dir.clone();
    let govet_bin = single_staged_path(req, &def.deps, GOVET_TOOL_GROUP)
        .context("locate staged heph-govet binary (govet_tool dep not staged?)")?;
    let crate::plugingo::toolchain::GoToolchain { go, goroot } = toolchain.await?;
    let runner = super::runner::runner_ref(&req.request, def.runner.as_ref());

    // `go list std` compiles nothing and reads no module, so the shared
    // GOCACHE would not help: its cache is a temporary directory in the
    // sandbox. The environment is the pinned one of every Go action, with
    // `CGO_ENABLED=0`: only a race build uses cgo, and it has no such target.
    let gocache = pkg_dir.join(".gocache");
    let mut env = crate::plugingo::toolchain::go_tool_env(
        &def.goos,
        &def.goarch,
        false,
        &def.goexperiment,
        &goroot,
        &gocache,
    );
    // A non-hermetic toolchain (a launcher or a nix wrapper) may need `PATH`
    // to start at all, as for `go.golist`. A hermetic one never reads it, and
    // a runner brings its own.
    let hermetic = matches!(
        crate::plugingo::toolchain::classify(&def.go_version),
        crate::plugingo::toolchain::Toolchain::Hermetic(_)
    );
    if def.runner.is_none()
        && !hermetic
        && let Ok(path) = std::env::var("PATH")
    {
        env.insert("PATH".to_string(), path);
    }
    // A throwaway module keeps `go` from reading a go.mod above the sandbox
    // (go.work is off in the pinned environment), as the std install target
    // does: a workspace's directives are no input of this target.
    let go_mod = pkg_dir.join("go.mod");
    std::fs::write(&go_mod, STD_LIST_GO_MOD)
        .with_context(|| format!("write the throwaway {go_mod:?}"))?;
    let args: Vec<OsString> = GO_LIST_ARGS.iter().map(OsString::from).collect();
    let output = run_captured(
        &go,
        args,
        &env,
        &pkg_dir,
        ProcessGroup::Inherit,
        runner,
        ctoken,
    )
    .await
    .context("wait for go list std")?;
    let facts_target = req.request.target.addr.format();
    let mut log = ToolLog::new(&mut req.request);
    if !output.status.success() {
        return Err(log.failed(&output).await.context("go list std failed"));
    }
    log.write(&output, Streams::STDERR).await;
    let listing = pkg_dir.join("std.json");
    std::fs::write(&listing, &output.stdout)
        .with_context(|| format!("write the std listing {listing:?}"))?;

    // heph-govet trims file names against GOROOT, which it learns only here
    // (it is built `-trimpath`). Nothing else: it resets the rest itself.
    let govet_env = HashMap::from([("GOROOT".to_string(), goroot.to_string_lossy().into_owned())]);
    let out_dir = pkg_dir.join(STD_FACTS_DIR);
    let stdout = exec_govet(
        std::path::Path::new(&govet_bin),
        govet_args(def, &listing, &out_dir),
        &govet_env,
        &pkg_dir,
        &mut log,
        super::runner::runner_ref(&req.request, def.runner.as_ref()),
        ctoken,
    )
    .await
    .map_err(|e| {
        e.context(ImportFactsError {
            import_path: None,
            facts_target: Some(facts_target),
            problem: ImportFactsProblem::RunFailed,
        })
    })?;
    anyhow::ensure!(
        stdout.is_empty(),
        "go.lint_std_facts: heph-govet wrote {} bytes on stdout in -std-facts mode: the \
         heph-govet that ran does not match this heph",
        stdout.len()
    );
    anyhow::ensure!(
        out_dir.is_dir(),
        "go.lint_std_facts: heph-govet did not produce {out_dir:?}"
    );
    Ok(())
}

/// Build the `@heph/go/std:_lint-facts` spec for a variant's coordinates. No
/// labels: reached only as a dep.
pub(crate) fn build_spec(
    addr: Addr,
    factors: &crate::plugingo::factors::Factors,
    go_version: &str,
    govet_addr: &Addr,
) -> hplugin::provider::TargetSpec {
    use hcore::htvalue::Value;
    let mut config: HashMap<String, Value> = HashMap::from([
        ("goos".to_string(), Value::String(factors.goos.clone())),
        ("goarch".to_string(), Value::String(factors.goarch.clone())),
        (
            "go_version".to_string(),
            Value::String(go_version.to_string()),
        ),
        (
            "deps".to_string(),
            Value::Map(HashMap::from([(
                GOVET_TOOL_GROUP.to_string(),
                Value::List(vec![Value::String(govet_addr.format())]),
            )])),
        ),
    ]);
    if !factors.goexperiment.is_empty() {
        config.insert(
            "goexperiment".to_string(),
            Value::List(
                factors
                    .goexperiment
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }
    hplugin::provider::TargetSpec {
        addr,
        driver: DRIVER_LINT_STD_FACTS.to_string(),
        config,
        labels: vec![],
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::htvalue::Value;
    use hmodel::htpkg::PkgBuf;

    const HOST: crate::plugingo::toolchain::HostPlatform =
        crate::plugingo::toolchain::HostPlatform {
            goos: "linux",
            goarch: "amd64",
        };

    fn factors() -> crate::plugingo::factors::Factors {
        crate::plugingo::factors::Factors {
            goos: "linux".to_string(),
            goarch: "amd64".to_string(),
            ..Default::default()
        }
    }

    fn govet() -> Addr {
        Addr::new(
            PkgBuf::from("@heph/go/govet"),
            "govet".into(),
            Default::default(),
        )
    }

    fn spec(overrides: &[(&str, Value)]) -> hplugin::provider::TargetSpec {
        let mut s = build_spec(
            std_facts_addr(Default::default()),
            &factors(),
            "1.26.4",
            &govet(),
        );
        for (k, v) in overrides {
            s.config.insert(k.to_string(), v.clone());
        }
        s
    }

    async fn parse(spec: hplugin::provider::TargetSpec) -> anyhow::Result<TargetDef> {
        let ct = hcore::hasync::StdCancellationToken::new();
        Ok(GoLintStdFactsDriver::new()
            .with_host(HOST)
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(spec),
                },
                &ct,
            )
            .await?
            .target_def)
    }

    async fn hash(overrides: &[(&str, Value)]) -> Vec<u8> {
        parse(spec(overrides)).await.expect("parse").hash
    }

    /// Each coordinate and the toolchain move the key; a resource
    /// reservation does not.
    #[tokio::test]
    async fn def_hash_moves_on_each_coordinate_and_the_toolchain() {
        let base = hash(&[]).await;
        for (what, k, v) in [
            ("goos", "goos", Value::String("darwin".into())),
            ("goarch", "goarch", Value::String("arm64".into())),
            (
                "goexperiment",
                "goexperiment",
                Value::List(vec![Value::String("jsonv2".into())]),
            ),
            ("toolchain", "go_version", Value::String("1.26.5".into())),
        ] {
            assert_ne!(hash(&[(k, v)]).await, base, "{what} must move the def hash");
        }
        let mut res = spec(&[]);
        res.config.insert(
            "resources".to_string(),
            Value::Map([("cpu".to_string(), Value::Int(4))].into_iter().collect()),
        );
        assert_eq!(parse(res).await.expect("parse").hash, base);
    }

    fn parse_with(more: Vec<(String, Value)>) -> impl Future<Output = anyhow::Result<TargetDef>> {
        let mut s = spec(&[]);
        s.config.extend(more);
        parse(s)
    }

    #[tokio::test]
    async fn std_facts_hash_whether_they_read_a_probe_not_the_reference() {
        use crate::plugingo::toolchain_probe::tests::assert_hashes_whether_it_reads_a_probe;
        assert_hashes_whether_it_reads_a_probe("go_version", parse_with).await;
    }

    #[tokio::test]
    async fn std_facts_refuse_the_probe_of_another_toolchain_or_runner() {
        use crate::plugingo::toolchain_probe::tests::assert_refuses_another_probe;
        assert_refuses_another_probe("go_version", parse_with).await;
    }

    /// Nothing of a consumer can reach the spec: it has no field for a
    /// config, an import list or build tags, and no dep group but heph-govet.
    #[tokio::test]
    async fn spec_refuses_anything_of_a_consumer() {
        for (k, v) in [
            ("config", Value::String("//:.golangci.yml".into())),
            (
                "import_paths",
                Value::List(vec![Value::String("fmt".into())]),
            ),
            ("build_tags", Value::List(vec![Value::String("foo".into())])),
            // No target under race (`provider::is_lint_unit_name`).
            ("race", Value::Bool(true)),
        ] {
            assert!(parse(spec(&[(k, v)])).await.is_err(), "{k} must be refused");
        }
        let extra_dep = Value::Map(HashMap::from([
            (
                GOVET_TOOL_GROUP.to_string(),
                Value::List(vec![Value::String(govet().format())]),
            ),
            (
                "lib_fmt".to_string(),
                Value::List(vec![Value::String("//@heph/go/std/fmt:build_lib".into())]),
            ),
        ]));
        assert!(parse(spec(&[("deps", extra_dep)])).await.is_err());
    }

    /// The toolchain is staged as a tool, the output is the one directory.
    #[tokio::test]
    async fn stages_the_toolchain_and_declares_the_directory() {
        let def = parse(spec(&[])).await.expect("parse");
        assert!(
            def.inputs
                .iter()
                .any(|i| i.origin_id == crate::plugingo::toolchain::TOOLCHAIN_TOOL_ORIGIN),
            "toolchain input"
        );
        assert_eq!(def.outputs.len(), 1);
        assert_eq!(def.outputs[0].group, STD_FACTS_OUTPUT);
        assert!(matches!(
            &def.outputs[0].paths[0].content,
            Content::DirPath(d) if d == "@heph/go/std/std-facts"
        ));
    }

    /// `go list std` runs beside a throwaway go.mod of its own, so a go.mod
    /// above the sandbox (the workspace's) is never read. The fake `go`
    /// records the go.mod in its working directory, then fails the run.
    #[tokio::test]
    async fn go_list_std_runs_in_a_throwaway_module() {
        use crate::plugingo::deps::dep_origin;
        use hdriver_support::driver_managed::ManagedRunInput;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().join("ws");
        let pkg = ws.join(crate::plugingo::target_std::STD_PKG);
        std::fs::create_dir_all(&pkg).expect("mkdir pkg");
        // The workspace's own go.mod, above the sandbox package.
        std::fs::write(ws.join("go.mod"), "module example.com/ws\n").expect("write ws go.mod");
        let rec = dir.path().join("gomod.txt");
        let goroot = dir.path().join("tools").join("go");
        let go = goroot.join("bin").join("go");
        std::fs::create_dir_all(goroot.join("pkg").join("tool")).expect("mkdir pkg/tool");
        let govet_bin = dir.path().join("heph-govet");
        // Shell builtins only: a hermetic toolchain runs with no PATH.
        for (path, body) in [
            (
                &go,
                format!(
                    "[ -f go.mod ] && while IFS= read -r l; do printf '%s\\n' \"$l\"; done \
                     < go.mod > '{}'\nexit 1",
                    rec.display()
                ),
            ),
            (&govet_bin, "exit 99".to_string()),
        ] {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write fake");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let list = dir.path().join("govet.list");
        std::fs::write(&list, format!("{}\n", govet_bin.display())).expect("write list");
        let origin = dep_origin(GOVET_TOOL_GROUP);
        let mut inputs = vec![ManagedRunInput {
            input: hplugin::driver::RunInput {
                artifact: hplugin::driver::inputartifact::InputArtifact {
                    r#type: hplugin::driver::inputartifact::Type::Dep,
                    origin_id: origin.clone(),
                    content: Arc::new(hcore::hartifactcontent::FileContent::new("unused")),
                },
                hash: Default::default(),
                origin_id: origin,
                source_addr: govet(),
                filters: vec![],
                annotations: Default::default(),
            },
            list_path: Some(list.into()),
            unpack_root: std::path::PathBuf::new(),
            stage: None,
        }];
        inputs.extend(crate::plugingo::toolchain_probe::tests::staged(
            goroot.parent().expect("tools dir"),
            &[go.clone()],
            true,
        ));

        let def = parse(spec(&[])).await.expect("parse");
        let id = "t".to_string();
        let req = ManagedRunRequest {
            request: hplugin::driver::RunRequest::new(&id, &def, dir.path()),
            sandbox_dir: dir.path().to_path_buf(),
            sandbox_ws_dir: ws,
            sandbox_pkg_dir: pkg,
            inputs,
        };
        let ct = hcore::hasync::StdCancellationToken::new();
        let Err(err) = GoLintStdFactsDriver::new()
            .with_host(HOST)
            .run(req, &ct)
            .await
        else {
            panic!("the fake go fails the run");
        };
        assert!(
            format!("{err:#}").contains("go list std failed"),
            "the run got as far as go list: {err:#}"
        );
        assert_eq!(
            std::fs::read_to_string(&rec).ok().as_deref(),
            Some(STD_LIST_GO_MOD),
            "go list std ran with no go.mod of its own"
        );
    }

    #[test]
    fn std_facts_addr_shape() {
        let args = BTreeMap::from([("v".to_string(), "x".to_string())]);
        let a = std_facts_addr(args.clone());
        assert!(is_std_facts_addr(&a));
        assert_eq!(a.args, args);
        let per_pkg = Addr::new(
            PkgBuf::from("@heph/go/std/fmt"),
            LINT_FACTS_TARGET.into(),
            args,
        );
        assert!(!is_std_facts_addr(&per_pkg));
        assert_eq!(
            staged_std_facts_path(std::path::Path::new("/ws"), "vendor/golang.org/x/net/idna"),
            std::path::Path::new("/ws/@heph/go/std/std-facts/vendor/golang.org/x/net/idna.facts")
        );
    }
}
