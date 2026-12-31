//! `go.toolchain_probe`: a launcher toolchain's GOROOT as a cached target
//! output.
//!
//! The provider synthesizes one probe per toolchain and consumer runner at
//! `//@heph/go/probe:goroot@tool=<toolchain>,runner=<runner|local>`. The probe
//! stages the toolchain as a per-file read-only tool, classifies it by the one
//! rule consumers use ([`toolchain::classify_staged`]), and records
//! [`ProbeRecord`]. For a tree it spawns nothing. A launcher is asked `go env
//! GOROOT GOVERSION` in the probe environment, through the consumer's runner.
//!
//! - **Cached on this machine only**, because its output names a host path. With
//!   no runner it declares that GOROOT in `host_paths`, so a Go that is gone
//!   turns a hit into a miss. Under a runner the GOROOT is in the runner's
//!   environment, and the runner's fingerprint stands for it.
//! - **The host launcher's recorded GOVERSION is checked**: a launcher
//!   carrying a `# heph-goversion:` line must match what the probe finds.
//! - The def hash is [`PROBE_FORMAT_VERSION`] alone. The toolchain and the
//!   runner key the probe through their hashouts, and a runner's address is in
//!   no def hash.

use crate::plugingo::toolchain::{
    self, HostRegime, ProbedGo, Shape, Staged, TOOLCHAIN_TOOL_ORIGIN, ToolchainEventReason,
    ToolchainInput,
};
use anyhow::Context;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::TargetAddr;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutputPath};
use hplugin::driver::targetdef::{CacheConfig, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse,
};
use hplugin::htspec::Spec;
use hplugin::provider::TargetSpec;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::io::Read as _;
use std::sync::Arc;

/// Driver name of the probe target.
pub const PROBE_DRIVER: &str = "go.toolchain_probe";
/// The probe's package: outside `@heph/go/toolchain/`, so it is never read as
/// a version.
pub const PROBE_PKG: &str = "@heph/go/probe";
/// The probe's target name.
pub const PROBE_NAME: &str = "goroot";
/// The `runner` arg of a probe whose consumer runs with no runner.
pub const PROBE_LOCAL_RUNNER: &str = "local";
/// The record file, relative to the probe's package.
pub const PROBE_RECORD_FILE: &str = "goroot.json";
/// Bump when the record or how it is computed changes.
pub const PROBE_FORMAT_VERSION: u32 = 1;

/// The host launcher's GOVERSION line, `# heph-goversion: <GOVERSION>`.
pub(crate) const GOVERSION_MARKER: &str = "# heph-goversion: ";

/// How much of a staged launcher the GOVERSION check reads. The host launcher
/// is three short lines; a launcher that is a real `go` binary is megabytes and
/// carries no marker in its head.
const MARKER_SCAN_LIMIT: u64 = 4096;

/// What a probe wrote: `{"shape":"tree"}` or
/// `{"shape":"launcher","goroot":…,"goversion":…}`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "shape", rename_all = "lowercase")]
pub enum ProbeRecord {
    Tree,
    Launcher { goroot: String, goversion: String },
}

impl ProbeRecord {
    pub(crate) fn shape(&self) -> Shape {
        match self {
            Self::Tree => Shape::Tree,
            Self::Launcher { .. } => Shape::Launcher,
        }
    }

    /// Parse a record a consumer read. A malformed one fails naming the probe,
    /// the toolchain and its first 200 bytes.
    pub(crate) fn parse(raw: &[u8], probe: &str, toolchain: &str) -> anyhow::Result<Self> {
        let checked = serde_json::from_slice::<Self>(raw)
            .map_err(anyhow::Error::from)
            .and_then(|r| {
                if let Self::Launcher { goroot, .. } = &r {
                    toolchain::check_probed_goroot(goroot)?;
                }
                Ok(r)
            });
        checked.with_context(|| {
            let head = raw.get(..200).unwrap_or(raw);
            format!(
                "malformed GOROOT record from probe {probe} of Go toolchain {toolchain}; it \
                 begins {:?}",
                String::from_utf8_lossy(head)
            )
        })
    }
}

/// The probe for `toolchain` under a consumer's `runner`. Both are
/// canonical spellings, so every spelling of one pair names one probe.
pub fn probe_addr(toolchain: &Addr, runner: Option<&Addr>) -> Addr {
    Addr::new(
        PkgBuf::from(PROBE_PKG),
        PROBE_NAME.to_string(),
        BTreeMap::from([
            ("tool".to_string(), toolchain.format()),
            (
                "runner".to_string(),
                runner.map_or_else(|| PROBE_LOCAL_RUNNER.to_string(), Addr::format),
            ),
        ]),
    )
}

/// The probe of a consumer's own pair, its toolchain (`gotool`) and its
/// `runner`. `None` for a pinned version: that SDK is a tree and has no probe.
pub(crate) fn own_probe_addr(gotool: &str, runner: Option<&Addr>) -> anyhow::Result<Option<Addr>> {
    if matches!(
        toolchain::classify(gotool),
        toolchain::Toolchain::Hermetic(_)
    ) {
        return Ok(None);
    }
    let tool = toolchain::toolchain_tool_addr(gotool)?;
    Ok(Some(probe_addr(&tool, runner)))
}

/// Refuse a `toolchain_probe` other than `${runtime_read://<probe>}` of the
/// consumer's own pair ([`own_probe_addr`]).
///
/// The run takes its GOROOT from the record. A key holds only that a record is
/// read, not its content or which one it is. The toolchain and the runner are
/// hashed inputs, so the probe that follows from them is safe to leave out. With
/// any other probe, two targets with different GOROOTs would share one key.
pub(crate) fn check_own_probe(
    probe: Option<&Deferred<String>>,
    gotool: &str,
    runner: Option<&TargetAddr>,
    pkg: &PkgBuf,
) -> anyhow::Result<()> {
    use hcore::template::{Piece, RUNTIME_READ_KIND};
    let Some(probe) = probe else {
        return Ok(());
    };
    let raw = probe.raw();
    let runner = runner.map(|r| &r.r#ref);
    let Some(own) = own_probe_addr(gotool, runner)? else {
        anyhow::bail!(
            "`toolchain_probe` is {raw:?}, and the pinned Go version {gotool:?} has no probe: \
             remove `toolchain_probe`"
        );
    };
    if let [Piece::Ref(r)] = hcore::template::parse(raw)
        .with_context(|| format!("parse `toolchain_probe` {raw:?}"))?
        .as_slice()
        && r.kind == Some(RUNTIME_READ_KIND)
    {
        let named = TargetAddr::parse(r.arg, pkg)
            .with_context(|| format!("parse the address in `toolchain_probe` {raw:?}"))?;
        if named.r#ref == own && named.output.is_none() && named.filters.is_empty() {
            return Ok(());
        }
    }
    anyhow::bail!(
        "`toolchain_probe` is {raw:?}, which is not the probe of this target's own Go toolchain \
         ({gotool}) and runner ({}). No cache key says which probe a target reads, so with \
         another one it would share its cache entries with targets of another GOROOT. Set \
         `toolchain_probe` to \"${{{RUNTIME_READ_KIND}:{}}}\", or name the toolchain and the \
         runner that its probe is of",
        runner.map_or_else(|| PROBE_LOCAL_RUNNER.to_string(), Addr::format),
        own.format()
    )
}

/// Whether `addr` is in the probe's package and named like it.
pub(crate) fn is_probe(addr: &Addr) -> bool {
    addr.package.as_str() == PROBE_PKG && addr.name == PROBE_NAME
}

/// The spec of the probe at `addr`. Its args must be the canonical `tool` and
/// `runner` [`probe_addr`] writes, and nothing else.
pub(crate) fn build_spec(addr: &Addr) -> anyhow::Result<TargetSpec> {
    let shape = "`//@heph/go/probe:goroot@tool=<toolchain>,runner=<runner address or local>`";
    let (Some(tool), Some(runner)) = (addr.args.get("tool"), addr.args.get("runner")) else {
        anyhow::bail!("{} must be spelled {shape}", addr.format());
    };
    anyhow::ensure!(
        addr.args.len() == 2,
        "{} must be spelled {shape}, with no other args",
        addr.format()
    );
    let canonical = |raw: &str, what: &str| -> anyhow::Result<Addr> {
        let parsed = hmodel::htaddr::parse_addr(raw)
            .with_context(|| format!("{}: `{what}` is not a target address", addr.format()))?;
        anyhow::ensure!(
            parsed.format() == raw,
            "{}: `{what}` must be canonical, {}",
            addr.format(),
            parsed.format()
        );
        Ok(parsed)
    };
    let tool = canonical(tool, "tool")?;
    let runner = if runner == PROBE_LOCAL_RUNNER {
        None
    } else {
        Some(canonical(runner, "runner")?)
    };
    let config = HashMap::from([
        ("tool".to_string(), Value::String(tool.format())),
        (
            "runner".to_string(),
            Value::String(
                runner
                    .as_ref()
                    .map_or_else(|| PROBE_LOCAL_RUNNER.to_string(), Addr::format),
            ),
        ),
    ]);
    Ok(TargetSpec {
        addr: addr.clone(),
        driver: PROBE_DRIVER.to_string(),
        config,
        labels: vec!["go-toolchain-probe".to_string()],
        ..Default::default()
    })
}

/// Config of a `go.toolchain_probe` target.
#[derive(Spec)]
struct ProbeSpec {
    /// The toolchain to probe: a target address, staged as a per-file tool.
    #[spec(required)]
    tool: String,
    /// The consumer's exec runner, or `"local"` for none.
    runner: String,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ProbeDef {
    /// The toolchain target, for errors and events, and to tell the host
    /// toolchain apart. Off the hash, like `runner`: the toolchain input's
    /// hashout keys the probe.
    toolchain: Addr,
    /// Off the hash: it keys the probe through the runner input's hashout.
    runner: Option<TargetAddr>,
}

impl Hash for ProbeDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        PROBE_FORMAT_VERSION.hash(state);
    }
}

pub struct GoToolchainProbeDriver {
    default_runner: Option<String>,
}

impl GoToolchainProbeDriver {
    pub fn new() -> Self {
        Self {
            default_runner: None,
        }
    }

    /// The plugin's `runner:` option. The provider always names a runner (or
    /// `local`) in the probe's args, so this applies to a hand-written probe.
    #[must_use]
    pub fn with_default_runner(mut self, runner: Option<String>) -> Self {
        self.default_runner = runner;
        self
    }
}

impl Default for GoToolchainProbeDriver {
    fn default() -> Self {
        Self::new()
    }
}

/// The value of the staged launcher's `# heph-goversion:` line, or `None` when
/// it has none (a target-mode launcher, not checked). A line that appears twice,
/// or whose value is empty, non-UTF-8 or holds a control byte (a `\r`), is
/// malformed.
pub(crate) fn parse_goversion_marker(bytes: &[u8]) -> anyhow::Result<Option<String>> {
    let key = GOVERSION_MARKER.trim_end().as_bytes();
    let mut found: Option<String> = None;
    for line in bytes.split(|b| *b == b'\n') {
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let value = rest.strip_prefix(b" ").unwrap_or(rest);
        let value = std::str::from_utf8(value)
            .map_err(|e| anyhow::anyhow!("its `# heph-goversion:` value is not UTF-8: {e}"))?;
        anyhow::ensure!(!value.is_empty(), "its `# heph-goversion:` line is empty");
        anyhow::ensure!(
            !value.chars().any(char::is_control),
            "its `# heph-goversion:` value {value:?} holds a control byte"
        );
        anyhow::ensure!(
            found.is_none(),
            "it has more than one `# heph-goversion:` line"
        );
        found = Some(value.to_string());
    }
    Ok(found)
}

/// The head of the staged launcher, for [`parse_goversion_marker`].
fn read_launcher_head(go: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    let mut head = Vec::new();
    std::fs::File::open(go)
        .and_then(|f| f.take(MARKER_SCAN_LIMIT).read_to_end(&mut head))
        .with_context(|| format!("read the staged launcher {}", go.display()))?;
    Ok(head)
}

#[async_trait]
impl ManagedDriver for GoToolchainProbeDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "toolchain_probe".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        ProbeSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let pkg = addr.package.clone();
        let spec = ProbeSpec::from(&req.target_spec.config).context("parse go.toolchain_probe")?;
        let tool = TargetAddr::parse(&spec.tool, &pkg)
            .with_context(|| format!("go.toolchain_probe: `tool` {:?}", spec.tool))?;
        let (runner, runner_input) = crate::plugingo::runner::parse_runner_with_default(
            &spec.runner,
            self.default_runner.as_deref(),
            &pkg,
        )?;
        let mut inputs = vec![toolchain::toolchain_tool_input(tool.clone())];
        inputs.extend(runner_input);
        let def = ProbeDef {
            toolchain: tool.r#ref.clone(),
            runner,
        };
        let hash = crate::plugingo::parse_util::def_hash("go_toolchain_probe", addr, &def);
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs,
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![OutputPath {
                        content: Content::FilePath(crate::plugingo::parse_util::pkg_path(
                            pkg.as_str(),
                            PROBE_RECORD_FILE,
                        )),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                // This machine only: the record names a host path.
                cache: CacheConfig::on(false),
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
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def_de::<ProbeDef>();
        let probe = req.request.target.addr.format();
        let runner_name = def
            .runner
            .as_ref()
            .map_or_else(|| PROBE_LOCAL_RUNNER.to_string(), |r| r.r#ref.format());
        let toolchain_name = def.toolchain.format();
        let input = ToolchainInput::from_inputs(&req.inputs, TOOLCHAIN_TOOL_ORIGIN)
            .with_context(|| format!("probe {probe} of Go toolchain {toolchain_name}"))?;
        let (staged, marker) = hcore::blocking::run(move || {
            let staged = input.classify()?;
            let marker = match &staged {
                Staged::Tree { .. } => None,
                Staged::Launcher { go } => parse_goversion_marker(&read_launcher_head(go)?)
                    .with_context(|| {
                        format!(
                            "the launcher of Go toolchain {} is malformed",
                            input.toolchain
                        )
                    })?,
            };
            anyhow::Ok((staged, marker))
        })
        .await
        .with_context(|| format!("probe {probe} of Go toolchain {toolchain_name}"))?;

        let record = match staged {
            Staged::Tree { .. } => ProbeRecord::Tree,
            Staged::Launcher { go } => {
                let host = (def.toolchain == toolchain::host_toolchain_addr())
                    .then(|| HostRegime::of(def.runner.as_ref()));
                toolchain::toolchain_probe_event(
                    &probe,
                    &toolchain_name,
                    ToolchainEventReason::ProbeCacheMiss,
                    host,
                );
                let runner = crate::plugingo::runner::runner_ref(&req.request, def.runner.as_ref());
                let ProbedGo { goroot, goversion } =
                    toolchain::probe_go_env(&go, &req.sandbox_dir, runner, ctoken)
                        .await
                        .with_context(|| {
                            format!(
                                "probe {probe} of Go toolchain {toolchain_name} (a launcher) \
                                 under runner {runner_name}"
                            )
                        })?;
                if let Some(recorded) = marker
                    && recorded != goversion
                {
                    anyhow::bail!(
                        "probe {probe}: Go toolchain {toolchain_name} was made by a Go reporting \
                         GOVERSION {recorded}, but the Go found under runner {runner_name} \
                         reports {goversion}. The runner's Go changed without its fingerprint \
                         moving.\n\
                         Fix: change the fingerprint of runner {runner_name} so the host \
                         toolchain is probed again."
                    );
                }
                ProbeRecord::Launcher { goroot, goversion }
            }
        };

        let bytes = serde_json::to_vec(&record).context("serialize the probe record")?;
        let out = req.sandbox_pkg_dir.join(PROBE_RECORD_FILE);
        tokio::fs::create_dir_all(&req.sandbox_pkg_dir)
            .await
            .with_context(|| format!("create {}", req.sandbox_pkg_dir.display()))?;
        tokio::fs::write(&out, bytes)
            .await
            .with_context(|| format!("write {}", out.display()))?;

        // Declared only without a runner. The engine checks `host_paths` on this
        // host's filesystem, and a runner's GOROOT can be inside an image.
        let host_paths =
            match &record {
                ProbeRecord::Launcher { goroot, .. } if def.runner.is_none() => {
                    vec![hplugin::driver::HostPath::new(goroot).with_context(|| {
                        format!("probe {probe}: GOROOT {goroot:?} as a host path")
                    })?]
                }
                _ => vec![],
            };
        Ok(ManagedRunResponse {
            artifacts: vec![],
            host_paths,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::plugingo::toolchain::resolve_go_toolchain;
    use hdriver_support::driver_managed::ManagedRunInput;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    pub(crate) const TC: &str = "//tc:go";

    /// A shell script at `path`, builtins only (the probe runs with no PATH).
    pub(crate) fn script(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    /// A `go` that counts its runs into `<dir>/count` and then runs `body`.
    pub(crate) fn counting_go(go: &Path, dir: &Path, body: &str) {
        script(go, &format!("echo x >> '{}/count'\n{body}", dir.display()));
    }

    pub(crate) fn runs(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("count"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    /// `${<kind>://<the probe of the pair>}`.
    fn probe_ref(kind: &str, tool: &str, runner: Option<&str>) -> String {
        let addr = |a: &str| hmodel::htaddr::parse_addr(a).expect("an address");
        let probe = probe_addr(&addr(tool), runner.map(addr).as_ref());
        format!("${{{kind}:{}}}", probe.format())
    }

    /// A consumer's config for a toolchain in its option `gotool`, a `runner`
    /// and a `toolchain_probe`.
    fn pair(
        gotool: &str,
        tool: &str,
        runner: Option<&str>,
        probe: Option<String>,
    ) -> Vec<(String, Value)> {
        let text = |v: &str| Value::String(v.to_string());
        let mut config = vec![(gotool.to_string(), text(tool))];
        config.extend(runner.map(|r| ("runner".to_string(), text(r))));
        config.extend(probe.map(|p| ("toolchain_probe".to_string(), text(&p))));
        config
    }

    /// For a driver whose `parse` takes some more config: its def hash holds
    /// whether it reads a probe, and not which one.
    pub(crate) async fn assert_hashes_whether_it_reads_a_probe<F>(
        gotool: &str,
        parse: impl Fn(Vec<(String, Value)>) -> F,
    ) where
        F: Future<Output = anyhow::Result<TargetDef>>,
    {
        let hash = async |runner, probe| {
            let def = parse(pair(gotool, TC, runner, probe)).await;
            def.expect("its own probe").hash
        };
        let own = |runner| Some(probe_ref("runtime_read", TC, runner));
        let local = hash(None, own(None)).await;
        for runner in ["//r:a", "//r:b"] {
            let under = hash(Some(runner), own(Some(runner))).await;
            assert_eq!(local, under, "{runner}");
        }
        assert_ne!(hash(None, None).await, local);
    }

    /// A driver whose `parse` takes some more config refuses every
    /// `toolchain_probe` but its own pair's, and names that one.
    pub(crate) async fn assert_refuses_another_probe<F>(
        gotool: &str,
        parse: impl Fn(Vec<(String, Value)>) -> F,
    ) where
        F: Future<Output = anyhow::Result<TargetDef>>,
    {
        let (a, b) = (Some("//r:a"), Some("//r:b"));
        let read = |tool, runner| probe_ref("runtime_read", tool, runner);
        let own = read(TC, a);
        for (runner, given) in [
            (a, read("//tc:other", a)),
            (a, read(TC, b)),
            (a, read(TC, None)),
            (None, read(TC, a)),
            (a, "${runtime_read://p:other}".to_string()),
            (a, "/usr/local/go".to_string()),
            (a, format!("{own} ")),
            (a, format!("{own}{own}")),
            (a, own.replace("}", "|g}")),
            (a, probe_ref("read", TC, a)),
            (a, probe_ref("src", TC, a)),
        ] {
            let refused = parse(pair(gotool, TC, runner, Some(given.clone()))).await;
            let why = refused.err().unwrap_or_else(|| panic!("{given} is taken"));
            let why = format!("{why:#}");
            for part in [
                format!("{given:?}"),
                format!("Set `toolchain_probe` to \"{}\"", read(TC, runner)),
            ] {
                assert!(why.contains(&part), "no {part} in {why}");
            }
        }
        let pinned = parse(pair(gotool, "1.27.4", a, Some(own))).await;
        let why = format!("{:#}", pinned.err().expect("a pinned SDK has no probe"));
        assert!(why.contains("remove `toolchain_probe`"), "{why}");
    }

    /// The toolchain tool input staged as `files` (absolute) under `root`,
    /// with a `Support` input when `tree`.
    pub(crate) fn staged(root: &Path, files: &[PathBuf], tree: bool) -> Vec<ManagedRunInput> {
        let list = root.join("tool.list");
        let text: String = files.iter().map(|f| format!("{}\n", f.display())).collect();
        std::fs::write(&list, text).expect("write list");
        let input = |ty, list_path| ManagedRunInput {
            input: hplugin::driver::RunInput {
                artifact: hplugin::driver::inputartifact::InputArtifact {
                    r#type: ty,
                    origin_id: TOOLCHAIN_TOOL_ORIGIN.to_string(),
                    content: Arc::new(hcore::hartifactcontent::FileContent::new("unused")),
                },
                hash: Default::default(),
                origin_id: TOOLCHAIN_TOOL_ORIGIN.to_string(),
                source_addr: hmodel::htaddr::parse_addr(TC).expect("addr"),
                filters: vec![],
                annotations: Default::default(),
            },
            list_path,
            unpack_root: root.to_path_buf(),
            stage: None,
        };
        let mut out = vec![input(
            hplugin::driver::inputartifact::Type::Dep,
            Some(list.into()),
        )];
        if tree {
            out.push(input(hplugin::driver::inputartifact::Type::Support, None));
        }
        out
    }

    pub(crate) async fn parse_probe(
        driver: &GoToolchainProbeDriver,
        runner: &str,
    ) -> anyhow::Result<TargetDef> {
        let runner_addr = (runner != PROBE_LOCAL_RUNNER)
            .then(|| hmodel::htaddr::parse_addr(runner).expect("runner"));
        let addr = probe_addr(
            &hmodel::htaddr::parse_addr(TC).expect("tc"),
            runner_addr.as_ref(),
        );
        let spec = build_spec(&addr)?;
        let ct = hcore::hasync::StdCancellationToken::new();
        Ok(driver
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

    /// Run the probe over `inputs` in a sandbox under `dir`, with request id
    /// `request_id` (a fake runner host claims it).
    pub(crate) async fn run_probe(
        def: &TargetDef,
        dir: &Path,
        inputs: Vec<ManagedRunInput>,
        request_id: &str,
    ) -> (anyhow::Result<ManagedRunResponse>, PathBuf) {
        let id = request_id.to_string();
        let sandbox = dir.join("sandbox");
        let pkg_dir = sandbox.join("ws").join(PROBE_PKG);
        std::fs::create_dir_all(&pkg_dir).expect("mkdir sandbox");
        let request = hplugin::driver::RunRequest::new(&id, def, &sandbox);
        let req = ManagedRunRequest {
            request,
            sandbox_dir: sandbox.clone(),
            sandbox_ws_dir: sandbox.join("ws"),
            sandbox_pkg_dir: pkg_dir.clone(),
            inputs,
        };
        let ct = hcore::hasync::StdCancellationToken::new();
        let res = GoToolchainProbeDriver::new().run(req, &ct).await;
        (res, pkg_dir.join(PROBE_RECORD_FILE))
    }

    /// A launcher `go` at `<dir>/tc/bin/go` reporting `goroot` and `version`,
    /// with `extra` lines at its head (a marker).
    fn launcher(dir: &Path, extra: &str, goroot: &str, version: &str) -> PathBuf {
        let go = dir.join("tc").join("bin").join("go");
        counting_go(
            &go,
            dir,
            &format!("{extra}\nprintf '%s\\n' '{goroot}' '{version}'"),
        );
        go
    }

    fn record(path: &Path) -> ProbeRecord {
        serde_json::from_slice(&std::fs::read(path).expect("record written")).expect("record json")
    }

    #[tokio::test]
    async fn parse_takes_the_toolchain_as_a_per_file_read_only_tool() {
        let def = parse_probe(&GoToolchainProbeDriver::new(), PROBE_LOCAL_RUNNER)
            .await
            .expect("parse");
        let tool = def
            .inputs
            .iter()
            .find(|i| i.origin_id == TOOLCHAIN_TOOL_ORIGIN)
            .expect("toolchain input");
        assert!(matches!(
            tool.mode,
            hplugin::driver::targetdef::InputMode::Tool
        ));
        assert_eq!(tool.r#ref.r#ref.format(), TC);
        assert!(tool.hashed && tool.runtime);
        for key in [
            hplugin::driver::input_facts::READ_ONLY_ANNOTATION,
            hplugin::driver::input_facts::STAGE_PER_FILE_ANNOTATION,
        ] {
            assert_eq!(tool.annotations.get(key).map(String::as_str), Some("true"));
        }
        assert_eq!(
            tool.annotations.get("unpack_root").map(String::as_str),
            Some(toolchain::GO_TOOLS_UNPACK_ROOT)
        );
        assert!(def.cache.enabled && !def.cache.remote_enabled, "D28");
        assert_eq!(def.inputs.len(), 1, "no runner input under `local`");
    }

    /// The runner keys the probe through its hashout, never its address.
    #[tokio::test]
    async fn the_runner_address_is_not_in_the_def_hash() {
        let d = GoToolchainProbeDriver::new();
        let a = parse_probe(&d, "//tools/a:runner").await.expect("a");
        let b = parse_probe(&d, "//tools/b:runner").await.expect("b");
        let local = parse_probe(&d, PROBE_LOCAL_RUNNER).await.expect("local");
        assert_eq!(a.hash, b.hash);
        assert_eq!(a.hash, local.hash);
        // The runner input is the runner the probe's `runner` arg names, so the
        // hashout that keys the probe is that runner's and no other's.
        let runner_input = |def: &TargetDef| {
            def.inputs
                .iter()
                .find(|i| i.origin_id == crate::plugingo::runner::RUNNER_ORIGIN)
                .map(|i| (i.r#ref.r#ref.format(), i.hashed))
        };
        assert_eq!(
            runner_input(&a),
            Some(("//tools/a:runner".to_string(), true)),
            "the runner keys the probe as a hashed input"
        );
        assert_eq!(
            runner_input(&b),
            Some(("//tools/b:runner".to_string(), true))
        );
        assert_eq!(runner_input(&local), None, "`local` names no runner");
    }

    /// A declared `resources` lands on the def and keys nothing.
    #[tokio::test]
    async fn declared_resources_reach_the_def_and_not_the_hash() {
        let d = GoToolchainProbeDriver::new();
        let plain = parse_probe(&d, PROBE_LOCAL_RUNNER).await.expect("plain");
        assert!(plain.resources.is_empty(), "undeclared: the engine default");
        let tc = hmodel::htaddr::parse_addr(TC).expect("tc");
        let mut spec = build_spec(&probe_addr(&tc, None)).expect("spec");
        spec.config.insert(
            "resources".to_string(),
            Value::Map(HashMap::from([("cpu".to_string(), Value::Int(2))])),
        );
        let declared = d
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(spec),
                },
                &hcore::hasync::StdCancellationToken::new(),
            )
            .await
            .expect("parse")
            .target_def;
        assert_eq!(declared.resources.declared("cpu"), Some("2"));
        assert_eq!(declared.hash, plain.hash);
    }

    #[test]
    fn build_spec_refuses_a_non_canonical_or_incomplete_address() {
        let tc = hmodel::htaddr::parse_addr(TC).expect("tc");
        assert!(build_spec(&probe_addr(&tc, None)).is_ok());
        let with = |args: &[(&str, &str)]| {
            Addr::new(
                PkgBuf::from(PROBE_PKG),
                PROBE_NAME.to_string(),
                args.iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect(),
            )
        };
        let extra = with(&[("tool", TC), ("runner", "local"), ("x", "y")]);
        assert!(build_spec(&extra).is_err(), "an extra arg");
        assert!(build_spec(&with(&[("tool", TC)])).is_err(), "no runner");
        assert!(
            build_spec(&with(&[("tool", "//tc:go@"), ("runner", "local")])).is_err(),
            "not canonical"
        );
        assert!(
            build_spec(&with(&[("tool", TC), ("runner", "//r:r")])).is_ok(),
            "a canonical runner"
        );
    }

    #[tokio::test]
    async fn tree_writes_tree_and_spawns_nothing() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let root = dir.path().join("tools");
        let go = root.join("sdk").join("bin").join("go");
        counting_go(&go, dir.path(), "exit 1");
        std::fs::create_dir_all(root.join("sdk/pkg/tool")).expect("pkg/tool");
        let def = parse_probe(&GoToolchainProbeDriver::new(), PROBE_LOCAL_RUNNER)
            .await
            .expect("parse");
        let (res, out) = run_probe(&def, dir.path(), staged(&root, &[go], true), "tree").await;
        let res = res.expect("run");
        assert_eq!(
            std::fs::read_to_string(&out).expect("record"),
            r#"{"shape":"tree"}"#
        );
        assert!(res.host_paths.is_empty());
        assert_eq!(runs(dir.path()), 0, "a tree spawns nothing");
    }

    #[tokio::test]
    async fn launcher_writes_goroot_and_goversion() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let goroot = dir.path().join("real-go");
        std::fs::create_dir_all(&goroot).expect("goroot");
        let go = launcher(dir.path(), "", &goroot.display().to_string(), "go1.99.1");
        let def = parse_probe(&GoToolchainProbeDriver::new(), PROBE_LOCAL_RUNNER)
            .await
            .expect("parse");
        let (res, out) = run_probe(
            &def,
            dir.path(),
            staged(&dir.path().join("tc"), &[go], false),
            "l",
        )
        .await;
        res.expect("run");
        assert_eq!(
            record(&out),
            ProbeRecord::Launcher {
                goroot: goroot.display().to_string(),
                goversion: "go1.99.1".to_string()
            }
        );
        assert_eq!(runs(dir.path()), 1);
    }

    async fn failing(body: &str) -> (String, PathBuf, hcore::fsutil::TempDir) {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let go = dir.path().join("tc").join("bin").join("go");
        counting_go(&go, dir.path(), body);
        let def = parse_probe(&GoToolchainProbeDriver::new(), PROBE_LOCAL_RUNNER)
            .await
            .expect("parse");
        let (res, out) = run_probe(
            &def,
            dir.path(),
            staged(&dir.path().join("tc"), &[go], false),
            "f",
        )
        .await;
        let err = match res {
            Ok(_) => panic!("the probe must fail on {body:?}"),
            Err(e) => format!("{e:#}"),
        };
        (err, out, dir)
    }

    #[tokio::test]
    async fn failed_probe_fails_the_target_with_stderr() {
        let (err, out, _dir) = failing("echo boom >&2; exit 3").await;
        assert!(err.contains("@heph/go/probe:goroot"), "{err}");
        assert!(err.contains(TC), "{err}");
        assert!(err.contains("launcher"), "{err}");
        assert!(err.contains("boom"), "{err}");
        assert!(!out.exists(), "nothing written, nothing cached");
    }

    #[tokio::test]
    async fn empty_output_fails_the_target() {
        let (err, out, _dir) = failing("exit 0").await;
        assert!(err.contains("two lines"), "{err}");
        assert!(!out.exists());
    }

    #[tokio::test]
    async fn non_utf8_output_fails_the_target() {
        let (err, out, _dir) = failing(r"printf '/go\377\ngo1.2\n'").await;
        assert!(err.contains("non-UTF-8"), "{err}");
        assert!(!out.exists());
    }

    /// A consumer reads the record and spawns no `go`.
    #[tokio::test]
    async fn consumer_reads_the_record_and_spawns_no_go() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let go = launcher(dir.path(), "", "/x", "go1.2");
        let inputs = staged(&dir.path().join("tc"), std::slice::from_ref(&go), false);
        let input = ToolchainInput::from_inputs(&inputs, TOOLCHAIN_TOOL_ORIGIN).expect("input");
        let staged = input.classify().expect("classify");
        let rec = ProbeRecord::parse(
            br#"{"shape":"launcher","goroot":"/opt/go","goversion":"go1.2"}"#,
            "//@heph/go/probe:goroot",
            TC,
        )
        .expect("record");
        let tc = resolve_go_toolchain(TC, Some("//p:p"), staged, Some(&rec)).expect("resolve");
        assert_eq!(tc.go, go);
        assert_eq!(tc.goroot, PathBuf::from("/opt/go"));
        assert_eq!(runs(dir.path()), 0);
    }

    #[test]
    fn record_tree_round_trips() {
        let json = serde_json::to_string(&ProbeRecord::Tree).expect("ser");
        assert_eq!(json, r#"{"shape":"tree"}"#);
        assert_eq!(
            ProbeRecord::parse(json.as_bytes(), "p", TC).expect("parse"),
            ProbeRecord::Tree
        );
    }

    #[test]
    fn record_launcher_round_trips() {
        let r = ProbeRecord::Launcher {
            goroot: "/usr/local/go".to_string(),
            goversion: "go1.27.4".to_string(),
        };
        let json = serde_json::to_string(&r).expect("ser");
        assert_eq!(
            json,
            r#"{"shape":"launcher","goroot":"/usr/local/go","goversion":"go1.27.4"}"#
        );
        assert_eq!(
            ProbeRecord::parse(json.as_bytes(), "p", TC).expect("parse"),
            r
        );
    }

    #[test]
    fn record_refuses_a_non_absolute_goroot() {
        assert!(toolchain::parse_probe_output(b"go\ngo1.2\n".to_vec()).is_err());
        let err = ProbeRecord::parse(
            br#"{"shape":"launcher","goroot":"go","goversion":"go1.2"}"#,
            "p",
            TC,
        )
        .expect_err("relative");
        assert!(format!("{err:#}").contains("not absolute"), "{err:#}");
    }

    #[test]
    fn record_refuses_a_multi_line_goroot() {
        assert!(toolchain::parse_probe_output(b"/a\n/b\ngo1.2\n".to_vec()).is_err());
        let err = ProbeRecord::parse(
            br#"{"shape":"launcher","goroot":"/a\n/b","goversion":"go1.2"}"#,
            "p",
            TC,
        )
        .expect_err("multi-line");
        assert!(format!("{err:#}").contains("line break"), "{err:#}");
    }

    #[test]
    fn record_malformed_names_probe_toolchain_and_head() {
        let raw = format!("{{\"shape\":\"weird\"{}", "x".repeat(400));
        let err = ProbeRecord::parse(raw.as_bytes(), "//@heph/go/probe:goroot@x", TC)
            .expect_err("malformed");
        let msg = format!("{err:#}");
        assert!(msg.contains("//@heph/go/probe:goroot@x"), "{msg}");
        assert!(msg.contains(TC), "{msg}");
        assert!(msg.contains("weird"), "{msg}");
        assert!(
            !msg.contains(&"x".repeat(250)),
            "only the first 200 bytes: {msg}"
        );
    }

    #[test]
    fn record_classification_disagreement_names_both() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let staged = Staged::Launcher {
            go: dir.path().join("go"),
        };
        let err = resolve_go_toolchain(TC, Some("//probe:p"), staged, Some(&ProbeRecord::Tree))
            .expect_err("disagreement");
        let msg = format!("{err:#}");
        assert!(msg.contains("launcher") && msg.contains("tree"), "{msg}");
        assert!(msg.contains("//probe:p") && msg.contains(TC), "{msg}");
    }

    /// A launcher read by a target that names no probe (a hand-written Go
    /// action) fails saying only generated targets read one.
    #[test]
    fn launcher_without_a_probe_names_the_generated_targets_rule() {
        let staged = Staged::Launcher {
            go: "/sb/bin/go".into(),
        };
        let err = resolve_go_toolchain(TC, None, staged, None).expect_err("no probe");
        let msg = format!("{err:#}");
        assert!(msg.contains(TC) && msg.contains("reads no probe"), "{msg}");
        assert!(
            msg.contains("Only the targets the Go provider generates read a probe"),
            "{msg}"
        );
    }

    // ---- the host launcher's GOVERSION marker ----

    fn marker(bytes: &[u8]) -> anyhow::Result<Option<String>> {
        parse_goversion_marker(bytes)
    }

    #[test]
    fn goversion_check_match() {
        assert_eq!(
            marker(b"#!/bin/sh\n# heph-goversion: go1.27.4\nexec x\n").expect("ok"),
            Some("go1.27.4".to_string())
        );
    }

    #[tokio::test]
    async fn goversion_check_mismatch() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let go = launcher(dir.path(), "# heph-goversion: go1.1", "/opt/go", "go1.2");
        let def = parse_probe(&GoToolchainProbeDriver::new(), PROBE_LOCAL_RUNNER)
            .await
            .expect("parse");
        let (res, out) = run_probe(
            &def,
            dir.path(),
            staged(&dir.path().join("tc"), &[go], false),
            "mm",
        )
        .await;
        let msg = format!("{:#}", res.err().expect("a mismatch fails"));
        assert!(msg.contains(TC), "{msg}");
        assert!(msg.contains("runner local"), "{msg}");
        assert!(msg.contains("go1.1") && msg.contains("go1.2"), "{msg}");
        assert!(msg.contains("fingerprint"), "{msg}");
        assert!(!out.exists(), "nothing cached");
    }

    #[test]
    fn goversion_check_no_line() {
        assert_eq!(
            marker(b"#!/bin/sh\nexec /usr/bin/go \"$@\"\n").expect("ok"),
            None
        );
    }

    #[test]
    fn goversion_check_line_twice() {
        let err = marker(b"# heph-goversion: go1\n# heph-goversion: go1\n").expect_err("twice");
        assert!(format!("{err:#}").contains("more than one"), "{err:#}");
    }

    #[test]
    fn goversion_check_empty_value() {
        assert!(marker(b"# heph-goversion: \n").is_err());
        assert!(marker(b"# heph-goversion:\n").is_err());
    }

    #[test]
    fn goversion_check_trailing_cr() {
        let err = marker(b"# heph-goversion: go1.23\r\n").expect_err("cr");
        assert!(format!("{err:#}").contains("control"), "{err:#}");
    }

    #[test]
    fn goversion_check_go1_23_against_go1_23_0() {
        let recorded = marker(b"# heph-goversion: go1.23\n").expect("ok");
        assert_ne!(recorded.as_deref(), Some("go1.23.0"), "byte for byte");
    }

    #[test]
    fn goversion_check_devel_version_with_spaces() {
        let v = "devel go1.24-abc123 Tue Jan 1 00:00:00 2026 +0000";
        assert_eq!(
            marker(format!("# heph-goversion: {v}\n").as_bytes()).expect("ok"),
            Some(v.to_string())
        );
    }

    #[test]
    fn goversion_check_non_utf8() {
        assert!(marker(b"# heph-goversion: go\xff1\n").is_err());
        // Non-UTF-8 elsewhere (a binary launcher) is not an error.
        assert_eq!(marker(b"\x7fELF\xff\xfe\n\x00\x01").expect("ok"), None);
    }

    // ---- host_paths ----

    struct PassThrough {
        request_id: String,
    }

    #[async_trait]
    impl hexecrunner::RunnerHost for PassThrough {
        fn owns(&self, request_id: &str) -> bool {
            request_id == self.request_id
        }
        fn alive(&self) -> bool {
            true
        }
        async fn prepare(
            &self,
            _request_id: &str,
            _addr: &TargetAddr,
            rewrite: hexecrunner::SpecRewrite,
            _tty: bool,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<hexecrunner::PrepareOutcome> {
            Ok(hexecrunner::PrepareOutcome {
                rewrite,
                supplies_environment: true,
            })
        }
    }

    #[tokio::test]
    async fn host_paths_only_without_a_runner() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let goroot = dir.path().join("real-go");
        std::fs::create_dir_all(&goroot).expect("goroot");
        let go = launcher(dir.path(), "", &goroot.display().to_string(), "go1.2");
        let tc = dir.path().join("tc");
        let d = GoToolchainProbeDriver::new();

        let local = parse_probe(&d, PROBE_LOCAL_RUNNER).await.expect("parse");
        let (res, _) = run_probe(
            &local,
            dir.path(),
            staged(&tc, std::slice::from_ref(&go), false),
            "hp-local",
        )
        .await;
        let paths: Vec<String> = res
            .expect("run")
            .host_paths
            .iter()
            .map(|p| p.as_str().to_string())
            .collect();
        assert_eq!(paths, vec![goroot.display().to_string()]);

        // Under a runner the GOROOT is the runner's: absent here, and still written.
        const REQ: &str = "req-probe-host-paths";
        hexecrunner::install_host(Arc::new(PassThrough {
            request_id: REQ.to_string(),
        }));
        let other = dir.path().join("other");
        let go = launcher(&other, "", "/runner/absent/goroot", "go1.2");
        let under = parse_probe(&d, "//tools/devenv:runner")
            .await
            .expect("parse");
        let (res, out) =
            run_probe(&under, &other, staged(&other.join("tc"), &[go], false), REQ).await;
        assert!(res.expect("run").host_paths.is_empty());
        assert_eq!(
            record(&out),
            ProbeRecord::Launcher {
                goroot: "/runner/absent/goroot".to_string(),
                goversion: "go1.2".to_string()
            }
        );
    }
}
