//! `go_lint_inspect` — what a package's lint does, as one document (A18).
//!
//! The per-package `lint-inspect` target reads the cached analyze reports the
//! gate reads and runs `heph-govet -explain` over the module's golangci config,
//! and writes two outputs: `text` (`lint-inspect.txt`, the human rendering)
//! and `json` (`lint-inspect.json`: the config, the enabled linters with what
//! enabled each (config:line), the caps, the exclusions, the suppressed
//! findings by reason, and the same rendering as `text`). Nothing in the host
//! knows of it (U27): it is read with the generic output flags,
//! `heph run //pkg:lint-inspect --cat-out --output text` (or `json`).
//!
//! Cacheable, and no other target reads it: after a passing `lint-check` it
//! runs only `-explain`, everything upstream being a cache hit.

use crate::plugingo::deps::{DepGroups, DepShape, dep_inputs};
use crate::plugingo::driver_lint::{
    GOVET_TOOL_GROUP, Suppressed, SuppressedRecord, merged_suppressed, read_reports, report_builds,
    report_unpack_root, single_staged_path,
};
use crate::plugingo::listed;
use crate::plugingo::parse_util::{def_hash, pkg_outputs};
use crate::plugingo::tool_log::{ProcessGroup, ToolLog, echo_failure, run_captured};
use anyhow::Context;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hdriver_support::run_log::Streams;
use hmodel::htaddr::Addr;
use hplugin::driver::targetdef::path::CodegenMode;
use hplugin::driver::targetdef::{CacheConfig, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse,
};
use hplugin::htspec::Spec;
use hplugin::provider::TargetSpec;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// The target's name: one per linted package, resolved on `get` only, never
/// listed (nothing selects it but its address; a failing gate names it).
pub(crate) const LINT_INSPECT_TARGET: &str = "lint-inspect";

/// The output group holding the human rendering, and its file.
pub(crate) const LINT_INSPECT_TEXT_GROUP: &str = "text";
const LINT_INSPECT_TEXT_FILE: &str = "lint-inspect.txt";

/// The output group holding the JSON document, and its file.
const LINT_INSPECT_JSON_GROUP: &str = "json";
const LINT_INSPECT_JSON_FILE: &str = "lint-inspect.json";

/// The document's `schema`. A bump is for a change to an existing field's
/// meaning; a new field is not one.
const LINT_INSPECT_SCHEMA: u32 = 1;

/// The `-explain` document version this heph reads (heph-govet's
/// `explainVersion`).
const EXPLAIN_VERSION: u64 = 1;

/// The sample of each suppression reason the document keeps, after merging the
/// reports (each report keeps its own sample of the same size).
const SAMPLE_CAP: usize = 20;

/// The tail of every "this heph-govet is not the one I read" error.
const GOVET_MISMATCH: &str = "heph-govet and the Go plugin come from one heph release; \
     rebuild heph-govet from it";

/// 1: the first version.
/// 2: two named outputs, `text` and `json`, in place of one unnamed JSON one.
const GO_LINT_INSPECT_FORMAT_VERSION: u32 = 2;

pub struct GoLintInspectDriver {
    /// Default exec runner for heph-govet, from the plugin's `runner:` option.
    default_runner: Option<String>,
}

impl GoLintInspectDriver {
    pub fn new() -> Self {
        Self {
            default_runner: None,
        }
    }

    /// Set the driver-wide default runner (the plugin's `runner:` option).
    #[must_use]
    pub fn with_default_runner(mut self, runner: Option<String>) -> Self {
        self.default_runner = runner;
        self
    }
}

impl Default for GoLintInspectDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Spec)]
struct GoLintInspectSpec {
    /// Dependencies, grouped by name → target addresses: `report` (the
    /// analyze targets' reports, as the gate reads them), `govet_tool` (the
    /// heph-govet binary) and `config` (the module's `.golangci.yml`).
    deps: HashMap<String, Vec<String>>,
    /// Per `report` dep, in order: the build it was analyzed under (A3), as
    /// on the gate.
    report_builds: Vec<String>,
    /// The module path (heph-govet's `-heph-module`).
    #[spec(required)]
    module_path: String,
    /// golangci-lint's `run.go` default: go.mod's `toolchain`, else `go` plus
    /// its `go` directive (heph-govet's `-heph-run-go`).
    #[spec(required)]
    run_go: String,
    /// Exec runner for heph-govet: a target address producing a
    /// `runner.json`. Absent, or `"local"`, spawns on the host.
    runner: String,
    /// What the target reserves from the resource pools while it runs.
    /// Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct GoLintInspectDef {
    #[serde(default)]
    deps: DepGroups,
    #[serde(default)]
    report_builds: Vec<String>,
    module_path: String,
    run_go: String,
    /// Absent from `Hash`: it reaches the key through its input's hashout
    /// (`plugingo::runner`).
    runner: Option<hplugin::driver::TargetAddr>,
}

impl Hash for GoLintInspectDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        GO_LINT_INSPECT_FORMAT_VERSION.hash(state);
        self.report_builds.hash(state);
        self.module_path.hash(state);
        self.run_go.hash(state);
    }
}

#[async_trait]
impl ManagedDriver for GoLintInspectDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "lint_inspect".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        GoLintInspectSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let pkg = req.target_spec.addr.package.clone();
        let spec =
            GoLintInspectSpec::from(&req.target_spec.config).context("parse go_lint_inspect")?;
        let mut inputs = dep_inputs(&spec.deps, &pkg, |group, i| match group {
            "report" => DepShape {
                annotations: BTreeMap::from([("unpack_root".to_string(), report_unpack_root(i))]),
                runtime: true,
            },
            // One shared binary, listed per file so it can be exec'd.
            GOVET_TOOL_GROUP => DepShape::staged(&[
                hdriver_support::stage::READ_ONLY_ANNOTATION,
                hdriver_support::stage::STAGE_PER_FILE_ANNOTATION,
            ]),
            _ => DepShape::staged(&[]),
        })?;
        let (runner, runner_input) = super::runner::parse_runner_with_default(
            &spec.runner,
            self.default_runner.as_deref(),
            &pkg,
        )?;
        inputs.extend(runner_input);

        let def = GoLintInspectDef {
            report_builds: report_builds(&spec.deps, spec.report_builds, "go_lint_inspect")?,
            deps: DepGroups::of(&spec.deps),
            module_path: spec.module_path,
            run_go: spec.run_go,
            runner,
        };
        let hash = def_hash("go_lint_inspect", &req.target_spec.addr, &def);
        let mut outputs = pkg_outputs(
            pkg.as_str(),
            &HashMap::from([
                (
                    LINT_INSPECT_TEXT_GROUP.to_string(),
                    vec![LINT_INSPECT_TEXT_FILE.to_string()],
                ),
                (
                    LINT_INSPECT_JSON_GROUP.to_string(),
                    vec![LINT_INSPECT_JSON_FILE.to_string()],
                ),
            ]),
            &CodegenMode::None,
        );
        // A stable order, `text` first: a reader of every group (a plain
        // `--cat-out`) gets the rendering, then the document.
        outputs.sort_by(|a, b| b.group.cmp(&a.group));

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
        echo_failure(&mut req, res).await
    }
}

impl GoLintInspectDriver {
    async fn run_inner(
        &self,
        req: &mut ManagedRunRequest<'_, '_>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<()> {
        let def = req.request.target.def_de::<GoLintInspectDef>();
        let package = req.request.target.addr.package.as_str().to_string();
        let selected = read_reports(&def.deps, &def.report_builds, req, "go_lint_inspect")?;
        let suppressed = merged_suppressed(&selected, SAMPLE_CAP);

        let bin = single_staged_path(req, &def.deps, GOVET_TOOL_GROUP)
            .context("locate staged heph-govet binary (govet_tool dep not staged?)")?;
        let config = single_staged_path(req, &def.deps, "config")
            .context("locate the staged golangci config (config dep not staged?)")?;
        let env = HashMap::from([("HEPH_GOVET_GOLANGCI_CONFIG".to_string(), config)]);
        let mut root = OsString::from("-heph-root=");
        root.push(req.sandbox_ws_dir.as_os_str());
        let args = vec![
            OsString::from("-explain"),
            root,
            OsString::from(format!("-heph-run-go={}", def.run_go)),
            OsString::from(format!("-heph-module={}", def.module_path)),
        ];
        let runner = super::runner::runner_ref(req.request.request_id, def.runner.as_ref());
        let pkg_dir = req.sandbox_pkg_dir.clone();
        let output = run_captured(
            std::path::Path::new(&bin),
            args,
            &env,
            &pkg_dir,
            ProcessGroup::Inherit,
            runner,
            ctoken,
        )
        .await
        .context("wait for heph-govet -explain")?;
        let mut log = ToolLog::new(&mut req.request);
        if !output.status.success() {
            if let Some(err) = older_govet(&output.stderr) {
                log.write(&output, Streams::BOTH).await;
                return Err(err);
            }
            return Err(log
                .failed(&output)
                .await
                .context("heph-govet -explain failed"));
        }
        log.write(&output, Streams::STDERR).await;
        let explain = parse_explain(&output.stdout)?;
        let doc = InspectDoc::new(package, explain, suppressed)?;
        let json = serde_json::to_vec_pretty(&doc).context("encode the lint-inspect document")?;
        std::fs::write(pkg_dir.join(LINT_INSPECT_JSON_FILE), json)
            .context("write the lint-inspect document")?;
        std::fs::write(pkg_dir.join(LINT_INSPECT_TEXT_FILE), &doc.text)
            .context("write the lint-inspect text")?;
        Ok(())
    }
}

/// The error for a heph-govet that predates `-explain`: Go's flag package
/// rejects the flag it does not define, before any heph code runs.
fn older_govet(stderr: &[u8]) -> Option<anyhow::Error> {
    let stderr = String::from_utf8_lossy(stderr);
    stderr
        .contains("flag provided but not defined: -explain")
        .then(|| {
            anyhow::anyhow!(
                "the pinned heph-govet is older than this heph: it has no -explain. \
                 {GOVET_MISMATCH}"
            )
        })
}

/// Decode heph-govet's `-explain` document, refusing a version this heph does
/// not read.
fn parse_explain(stdout: &[u8]) -> anyhow::Result<ExplainDoc> {
    let value: serde_json::Value =
        serde_json::from_slice(stdout).context("parse heph-govet -explain's output as JSON")?;
    match value.get("explain").and_then(serde_json::Value::as_u64) {
        Some(EXPLAIN_VERSION) => {}
        Some(v) if v > EXPLAIN_VERSION => anyhow::bail!(
            "the pinned heph-govet is newer than this heph: it writes -explain v{v}, and this \
             heph reads v{EXPLAIN_VERSION}. {GOVET_MISMATCH}"
        ),
        v => anyhow::bail!(
            "the pinned heph-govet is older than this heph: it writes -explain {}, and this \
             heph reads v{EXPLAIN_VERSION}. {GOVET_MISMATCH}",
            v.map_or_else(|| "with no version".to_string(), |v| format!("v{v}")),
        ),
    }
    serde_json::from_value(value).context("decode heph-govet -explain's document")
}

/// heph-govet's `-explain` document (tools/heph-govet/explain.go), less its
/// version.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct ExplainDoc {
    /// The config, workspace-relative.
    config: String,
    config_version: String,
    run_go: String,
    /// `linters.default`.
    default: String,
    linters: Vec<ExplainLinter>,
    max_issues_per_linter: i64,
    max_same_issues: i64,
    uniq_by_line: bool,
    exclusions: ExplainExclusions,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct ExplainLinter {
    name: String,
    /// `default: <group>`, `linters.enable`, `formatters.enable` or `always`.
    source: String,
    /// Where the `enable` entry is written (config:line).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    at: String,
    analyzers: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct ExplainExclusions {
    /// `linters.exclusions.generated`.
    generated: String,
    #[serde(default)]
    presets: Vec<ExplainEntry>,
    #[serde(default)]
    rules: Vec<ExplainEntry>,
    #[serde(default)]
    paths: Vec<ExplainEntry>,
    #[serde(default)]
    paths_except: Vec<ExplainEntry>,
}

/// One exclusion: `by` is the name a suppression record gives it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct ExplainEntry {
    by: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    what: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    at: String,
}

/// The caps golangci-lint applies to what it prints. Display only: the gate
/// fails on every finding (D13).
#[derive(Debug, serde::Serialize)]
struct Caps {
    max_issues_per_linter: i64,
    max_same_issues: i64,
    uniq_by_line: bool,
}

/// `lint-inspect.json`.
#[derive(Debug, serde::Serialize)]
struct InspectDoc {
    schema: u32,
    package: String,
    config: String,
    config_version: String,
    run_go: String,
    default: String,
    linters: Vec<ExplainLinter>,
    caps: Caps,
    exclusions: ExplainExclusions,
    /// By reason, over the reports the gate keeps (A3).
    suppressed: BTreeMap<String, Suppressed>,
    /// The human rendering of everything above.
    text: String,
}

impl InspectDoc {
    fn new(
        package: String,
        e: ExplainDoc,
        suppressed: BTreeMap<String, Suppressed>,
    ) -> anyhow::Result<Self> {
        let mut doc = Self {
            schema: LINT_INSPECT_SCHEMA,
            package,
            config: e.config,
            config_version: e.config_version,
            run_go: e.run_go,
            default: e.default,
            linters: e.linters,
            caps: Caps {
                max_issues_per_linter: e.max_issues_per_linter,
                max_same_issues: e.max_same_issues,
                uniq_by_line: e.uniq_by_line,
            },
            exclusions: e.exclusions,
            suppressed,
            text: String::new(),
        };
        let mut text = String::new();
        doc.render(&mut text)
            .context("render the lint-inspect text")?;
        doc.text = text;
        Ok(doc)
    }

    fn render(&self, t: &mut String) -> std::fmt::Result {
        let version = if self.config_version.is_empty() {
            String::new()
        } else {
            format!(" (version {})", self.config_version)
        };
        writeln!(
            t,
            "config: {}{version}, run.go {}",
            self.config, self.run_go
        )?;
        writeln!(
            t,
            "linters ({}, linters.default: {}):",
            self.linters.len(),
            self.default
        )?;
        let width = self.linters.iter().map(|l| l.name.len()).max().unwrap_or(0);
        for l in &self.linters {
            let at = if l.at.is_empty() {
                String::new()
            } else {
                format!(" at {}", l.at)
            };
            writeln!(
                t,
                "  {:width$}  {}{at} ({} analyzer{})",
                l.name,
                l.source,
                l.analyzers,
                if l.analyzers == 1 { "" } else { "s" },
            )?;
        }
        let cap = |n: i64| {
            if n > 0 {
                n.to_string()
            } else {
                "no limit".to_string()
            }
        };
        writeln!(
            t,
            "caps (display only): max-issues-per-linter {}, max-same-issues {}, uniq-by-line {}",
            cap(self.caps.max_issues_per_linter),
            cap(self.caps.max_same_issues),
            self.caps.uniq_by_line,
        )?;
        let ex = &self.exclusions;
        writeln!(t, "exclusions: generated {}", ex.generated)?;
        for (kind, entries) in [
            ("preset", &ex.presets),
            ("rule", &ex.rules),
            ("path", &ex.paths),
            ("paths-except", &ex.paths_except),
        ] {
            for e in entries {
                let what = if e.what.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", e.what)
                };
                let at = if e.at.is_empty() {
                    String::new()
                } else {
                    format!(" at {}", e.at)
                };
                writeln!(t, "  {kind} {}{what}{at}", e.by)?;
            }
        }
        let total: u64 = self.suppressed.values().map(|s| s.count).sum();
        writeln!(t, "suppressed: {total}")?;
        for (reason, s) in &self.suppressed {
            writeln!(t, "  {reason}: {}", s.count)?;
            for r in &s.sample {
                writeln!(t, "    {}", record_line(r))?;
            }
            if s.omitted > 0 {
                writeln!(t, "    … {} more", s.omitted)?;
            }
        }
        Ok(())
    }
}

/// One record, as the `text` output prints it.
fn record_line(r: &SuppressedRecord) -> String {
    let mut line = if r.posn.is_empty() {
        format!("{}: {} finding(s)", r.file, r.count)
    } else {
        format!("{}: {} ({})", r.posn, r.message, r.linter)
    };
    match (r.by.is_empty(), r.at.is_empty()) {
        (true, true) => {}
        (false, true) => line.push_str(&format!(" by {}", r.by)),
        (true, false) => line.push_str(&format!(" at {}", r.at)),
        (false, false) => line.push_str(&format!(" by {} at {}", r.by, r.at)),
    }
    line
}

/// Build a package's `lint-inspect` spec: the gate's `report` deps and
/// builds, plus the heph-govet binary and the config it explains.
pub fn build_lint_inspect_spec(
    addr: Addr,
    reports: &[crate::plugingo::driver_lint::ReportDep],
    govet_addr: &Addr,
    config_addr: &Addr,
    module_path: &str,
    run_go: &str,
) -> TargetSpec {
    let one = |a: &Addr| Value::List(vec![Value::String(a.format())]);
    let deps: HashMap<String, Value> = HashMap::from([
        (
            "report".to_string(),
            Value::List(
                reports
                    .iter()
                    .map(|r| Value::String(format!("{}|report", r.analyze.format())))
                    .collect(),
            ),
        ),
        (GOVET_TOOL_GROUP.to_string(), one(govet_addr)),
        ("config".to_string(), one(config_addr)),
    ]);
    let config = HashMap::from([
        ("deps".to_string(), Value::Map(deps)),
        (
            "report_builds".to_string(),
            Value::List(
                reports
                    .iter()
                    .map(|r| Value::String(r.build.clone()))
                    .collect(),
            ),
        ),
        (
            "module_path".to_string(),
            Value::String(module_path.to_string()),
        ),
        ("run_go".to_string(), Value::String(run_go.to_string())),
    ]);
    TargetSpec {
        addr,
        driver: listed::DRIVER_LINT_INSPECT.to_string(),
        config,
        // No labels: nothing selects it but its address.
        labels: vec![],
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn explain_json(version: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "explain": version,
            "config": ".golangci.yml",
            "config_version": "2",
            "run_go": "go1.22",
            "default": "none",
            "linters": [
                {"name": "gosec", "source": "linters.enable", "at": ".golangci.yml:5", "analyzers": 1},
                {"name": "typecheck", "source": "always", "analyzers": 1},
            ],
            "max_issues_per_linter": 50,
            "max_same_issues": 3,
            "uniq_by_line": true,
            "exclusions": {
                "generated": "lax",
                "presets": [{"by": "comments", "at": ".golangci.yml:9"}],
                "rules": [{"by": "linters.exclusions.rules[0]", "what": "path: _test.go", "at": ".golangci.yml:11"}],
                "paths": [],
                "paths_except": [],
            },
        }))
        .unwrap()
    }

    /// A18: a heph-govet that predates `-explain` (Go's flag package rejects
    /// the flag), or one that writes another version, is named as the pinned
    /// heph-govet not matching this heph.
    #[test]
    fn older_govet_is_named() {
        let err = older_govet(b"flag provided but not defined: -explain\nUsage of heph-govet:\n")
            .expect("an unknown -explain flag is an older heph-govet");
        assert!(
            err.to_string().contains("pinned heph-govet is older"),
            "{err}"
        );
        assert!(older_govet(b"some other failure").is_none());

        for v in [serde_json::Value::Null, serde_json::json!(0)] {
            let err = parse_explain(&explain_json(v)).unwrap_err().to_string();
            assert!(err.contains("pinned heph-govet is older"), "{err}");
        }
        let err = parse_explain(&explain_json(serde_json::json!(2)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("pinned heph-govet is newer"), "{err}");
        assert!(parse_explain(&explain_json(serde_json::json!(1))).is_ok());
    }

    /// The document carries the explain fields, the merged suppressions and
    /// their rendering: a linter's config:line and a nolint directive's
    /// position.
    #[test]
    fn document_renders_sources_and_suppressions() {
        let explain = parse_explain(&explain_json(serde_json::json!(1))).unwrap();
        let suppressed = BTreeMap::from([
            (
                "nolint".to_string(),
                Suppressed {
                    count: 3,
                    omitted: 1,
                    sample: vec![
                        SuppressedRecord {
                            linter: "gosec".into(),
                            posn: "m/a.go:9:2".into(),
                            message: "G101".into(),
                            by: "//nolint:gosec".into(),
                            at: "m/a.go:9".into(),
                            ..Default::default()
                        },
                        SuppressedRecord {
                            linter: "gosec".into(),
                            posn: "m/b.go:3:2".into(),
                            message: "G101".into(),
                            ..Default::default()
                        },
                    ],
                },
            ),
            (
                "generated".to_string(),
                Suppressed {
                    count: 4,
                    omitted: 0,
                    sample: vec![SuppressedRecord {
                        file: "m/gen.go".into(),
                        count: 4,
                        ..Default::default()
                    }],
                },
            ),
        ]);
        let doc = InspectDoc::new("m".to_string(), explain, suppressed).unwrap();
        let json = serde_json::to_value(&doc).unwrap();
        assert_eq!(json["schema"], 1);
        assert_eq!(json["package"], "m");
        assert_eq!(json["caps"]["max_same_issues"], 3);
        assert_eq!(json["linters"][0]["at"], ".golangci.yml:5");
        assert_eq!(json["suppressed"]["nolint"]["count"], 3);
        assert_eq!(json["suppressed"]["nolint"]["omitted"], 1);
        assert!(json["linters"][1].get("at").is_none(), "{json}");

        let text = &doc.text;
        for want in [
            "config: .golangci.yml (version 2), run.go go1.22\n",
            "gosec      linters.enable at .golangci.yml:5 (1 analyzer)\n",
            "typecheck  always (1 analyzer)\n",
            "max-issues-per-linter 50, max-same-issues 3, uniq-by-line true\n",
            "  rule linters.exclusions.rules[0] (path: _test.go) at .golangci.yml:11\n",
            "suppressed: 7\n",
            "  nolint: 3\n",
            "    m/a.go:9:2: G101 (gosec) by //nolint:gosec at m/a.go:9\n",
            "    m/b.go:3:2: G101 (gosec)\n",
            "    … 1 more\n",
            "    m/gen.go: 4 finding(s)\n",
        ] {
            assert!(text.contains(want), "{want:?} not in:\n{text}");
        }
    }
}
