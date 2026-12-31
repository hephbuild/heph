//! `go_format` / `go_format_check`: per-package Go formatting.
//!
//! Formatting is a whole-file rewrite (gofmt/gofumpt/goimports), not go/analysis.
//! It still uses the hermetic `heph-govet` binary, in its `-format` mode, so
//! there is no second expensive tool build. There are two targets, as for lint:
//!
//!   - `format` (`go_format`) is the fixer. It rewrites the sources and declares
//!     them `codegen=in_place`, so the engine writes them back over the tracked
//!     files.
//!   - `format-check` (`go_format_check`) runs `-format -check`. It fails the
//!     build when any file is not formatted, and writes nothing.
//!
//! The `formatters:` block of the workspace `.golangci.yml` names the formatters
//! and their settings. The file is passed via `HEPH_GOVET_GOLANGCI_CONFIG`, like
//! the lint config. Without it, gofmt runs.

use crate::plugingo::tool_log::{ProcessGroup, ToolLog, echo_failure, run_captured};
use anyhow::Context;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hdriver_support::run_log::Streams;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as TPath};
use hplugin::driver::targetdef::{CacheConfig, Input, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse,
};
use hplugin::htspec::Spec;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::plugingo::deps::{DepGroups, DepShape, dep_inputs};
use crate::plugingo::listed;
use crate::plugingo::parse_util::def_hash;

/// Dep group carrying the `heph-govet` binary (shared with lint; staged read-only).
const GOVET_TOOL_GROUP: &str = "govet_tool";

/// Bump to invalidate cached format results when the cfg/tool contract changes
/// in a way the tool's own input hash does not already capture.
///
/// Version 2 runs golangci-lint's formatters, and keys on the module path and
/// `run.go`.
const GO_FORMAT_FORMAT_VERSION: u32 = 2;

/// The output group the fix driver declares its rewritten sources under.
const SRC_OUTPUT_GROUP: &str = "src";

/// The fs glob naming a package's `.go` sources: every `.go` file directly in
/// `pkg`'s directory, for the `""` dep group ([`format_sources_addr`]).
///
/// `pkg` is a literal path, so its glob metacharacters are escaped for wax,
/// which the fs walker compiles this pattern with
/// ([`hbuiltins::pluginfs::escape_fs_literal`], which also escapes `\`).
pub fn format_sources_pattern(pkg: &str) -> String {
    if pkg.is_empty() {
        return "*.go".to_string();
    }
    format!("{}/*.go", hbuiltins::pluginfs::escape_fs_literal(pkg))
}

/// The fix driver's `in_place` output: the same files as
/// [`format_sources_pattern`], spelled in the output-glob dialect the
/// collector compiles (`escape_glob_literal`). The engine maps it back to an
/// fs glob with `pluginfs::output_fs_addr`. The result must be exactly
/// [`format_sources_addr`], because the in-place guard pairs the output with
/// the input by that address.
fn format_output_pattern(pkg: &str) -> String {
    if pkg.is_empty() {
        return "*.go".to_string();
    }
    format!(
        "{}/*.go",
        hplugin::driver::targetdef::path::escape_glob_literal(pkg)
    )
}

/// The `@heph/fs` glob target staging a package's `.go` sources. Going through
/// the fs driver, rather than listing the directory in the provider, gives
/// `format` the fs driver's answer about generated files: a `codegen = "copy"`
/// output written back into the package is not a source and is not staged.
pub fn format_sources_addr(pkg: &str) -> Addr {
    hbuiltins::pluginfs::glob_addr(&format_sources_pattern(pkg), &[])
}

/// Locate the single staged `heph-govet` binary and the optional config path.
fn govet_bin_and_config(
    req: &ManagedRunRequest<'_, '_>,
    deps: &DepGroups,
) -> anyhow::Result<(String, HashMap<String, String>)> {
    let bin = deps
        .staged_paths(req, GOVET_TOOL_GROUP)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("format: heph-govet tool not staged"))?;
    let mut env: HashMap<String, String> = HashMap::new();
    if let Some(cfg) = deps.staged_paths(req, "config")?.into_iter().next() {
        env.insert("HEPH_GOVET_GOLANGCI_CONFIG".to_string(), cfg);
    }
    Ok((bin, env))
}

/// Write the file list to a response file in the sandbox and return the
/// `@<path>` argument for it. Passing thousands of paths on argv would overflow
/// the OS limit (ARG_MAX); heph-govet expands `@file` (one path per line). The
/// list file lives beside the sources but is never a declared output, so it is
/// not collected.
fn arg_file(pkg_dir: &std::path::Path, files: &[String]) -> anyhow::Result<OsString> {
    let path = pkg_dir.join(".heph-format-files");
    std::fs::write(&path, files.join("\n"))
        .with_context(|| format!("write format arg file {path:?}"))?;
    let mut arg = OsString::from("@");
    arg.push(path.as_os_str());
    Ok(arg)
}

/// Turns the exit of `heph-govet -format` into the run's result. Rewriting
/// prints only diagnostics, so on success both streams go to the log.
/// [`ToolLog::failed`] handles a failure: it logs both streams, and writes the
/// target's own `log.txt` on an older host.
async fn format_outcome(
    log: &mut ToolLog<'_>,
    output: &std::process::Output,
) -> anyhow::Result<()> {
    if !output.status.success() {
        return Err(log
            .failed(output)
            .await
            .context("heph-govet -format failed"));
    }
    log.write(output, Streams::BOTH).await;
    Ok(())
}

/// Turns the exit of `heph-govet -format -check` into the run's result. Exit 0
/// or 1 is an answer, and stderr goes to the log. On exit 1, stdout lists the
/// files that need formatting: it goes in the error message, never in the log.
/// On any other exit the tool failed, and [`ToolLog::failed`] handles it.
async fn check_outcome(log: &mut ToolLog<'_>, output: &std::process::Output) -> anyhow::Result<()> {
    if matches!(output.status.code(), Some(0 | 1)) {
        log.write(output, Streams::STDERR).await;
    }
    match output.status.code() {
        Some(0) => Ok(()),
        Some(1) => {
            let list = String::from_utf8_lossy(&output.stdout);
            let files: Vec<&str> = list.lines().filter(|l| !l.is_empty()).collect();
            anyhow::bail!(
                "{} file(s) need formatting (run the `format` target):\n{}",
                files.len(),
                files
                    .iter()
                    .map(|f| format!("  {}", basename(f)))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        _ => Err(log
            .failed(output)
            .await
            .context("heph-govet -format -check failed")),
    }
}

/// Shared config for both format drivers.
#[derive(Spec)]
struct GoFormatSpec {
    /// Dependencies: the target addresses of each named group. The default
    /// (`""`) group is the package `.go` sources (one fs glob, see
    /// [`format_sources_addr`]). `govet_tool` is the binary, and `config` is the
    /// optional `.golangci.yml`.
    deps: HashMap<String, Vec<String>>,
    /// The package's module path, for gci's `localmodule` section (heph-govet's
    /// `-heph-module`). When it is empty, gci uses golangci-lint's own lookup,
    /// which finds no module in the sandbox.
    module_path: String,
    /// golangci-lint's `run.go` default, which gofumpt uses as its language
    /// version (heph-govet's `-heph-run-go`). It is go.mod's `toolchain`, else
    /// `go` plus its `go` directive. Empty means golangci-lint's fallback.
    run_go: String,
    /// Exec runner this tool runs under: a target address producing a
    /// `runner.json`, so the tool runs inside a described environment (a devenv
    /// shell, a container) instead of on the bare host. Absent, or the literal
    /// `"local"`, spawns on the host. It is a hashed dependency, so changing the
    /// environment re-keys this target.
    runner: String,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct GoFormatDef {
    check: bool,
    /// `-heph-module`; empty passes no flag.
    #[serde(default)]
    module_path: String,
    /// `-heph-run-go`; empty passes no flag.
    #[serde(default)]
    run_go: String,
    /// Exec runner for `heph-govet`. Deliberately absent from `Hash`: it reaches
    /// the cache key through the hashout of the input `parse` emits, as a
    /// `hash_dep` does. See `plugingo::runner`.
    runner: Option<hplugin::driver::TargetAddr>,
    /// Deliberately absent from `Hash`: see [`DepGroups`].
    #[serde(default)]
    deps: DepGroups,
}

impl Hash for GoFormatDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        GO_FORMAT_FORMAT_VERSION.hash(state);
        self.check.hash(state);
        self.module_path.hash(state);
        self.run_go.hash(state);
    }
}

/// Parse the shared inputs (sources, tool and config) into engine inputs. The
/// `config` group is hashed like the rest, so a config edit formats again. The
/// tool is staged read-only.
///
/// Every group is a set: each source is formatted on its own.
fn parse_inputs(
    spec: &GoFormatSpec,
    pkg: &hmodel::htpkg::PkgBuf,
) -> anyhow::Result<(Vec<Input>, DepGroups)> {
    // The tool is shared, so it is staged read-only. It is also staged per file,
    // which hardlinks and lists each file, so the listed path is the binary.
    // Whole-tree read-only staging symlinks the subtree and lists only its root
    // directory, and running a directory fails with EACCES.
    dep_inputs(&spec.deps, pkg, &[], |group, _| {
        if group == GOVET_TOOL_GROUP {
            DepShape::staged(&[
                hplugin::driver::input_facts::READ_ONLY_ANNOTATION,
                hplugin::driver::input_facts::STAGE_PER_FILE_ANNOTATION,
            ])
        } else {
            DepShape::staged(&[])
        }
    })
}

// ---------------------------------------------------------------------------
// The driver, in one of two modes:
//
// - fix (`go_format`): reformat sources, codegen=in_place;
// - check (`go_format_check`): fail when any file is not formatted.
// ---------------------------------------------------------------------------

pub struct GoFormatDriver {
    /// `false`: the fixer (`go_format`); `true`: the check gate
    /// (`go_format_check`). The def's hashed `check` field.
    check: bool,
    /// Default exec runner for this driver's tool, from the plugin's `runner:`
    /// option in the config yaml. A target's own `runner` field overrides it,
    /// and `"local"` there opts back out. See [`crate::plugingo::runner`].
    default_runner: Option<String>,
}

impl GoFormatDriver {
    /// The fixer (`go_format`, registered as `format`): rewrites the sources in
    /// place.
    pub fn fix() -> Self {
        Self {
            check: false,
            default_runner: None,
        }
    }

    /// The check gate (`go_format_check`, registered as `format_check`): fails
    /// when any file is not formatted, writes nothing.
    pub fn check() -> Self {
        Self {
            check: true,
            default_runner: None,
        }
    }

    /// Set the driver-wide default runner (the plugin's `runner:` option).
    /// `None` and `Some("local")` both mean "spawn on the host".
    #[must_use]
    pub fn with_default_runner(mut self, runner: Option<String>) -> Self {
        self.default_runner = runner;
        self
    }

    /// The driver's name in its def hash and its parse error.
    fn kind(&self) -> &'static str {
        if self.check {
            "go_format_check"
        } else {
            "go_format"
        }
    }
}

#[async_trait]
impl ManagedDriver for GoFormatDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: if self.check { "format_check" } else { "format" }.to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        GoFormatSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let pkg = req.target_spec.addr.package.clone();
        let spec = GoFormatSpec::from(&req.target_spec.config)
            .with_context(|| format!("parse {}", self.kind()))?;
        let (mut inputs, deps) = parse_inputs(&spec, &pkg)?;
        let (runner, runner_input) = super::runner::parse_runner_with_default(
            &spec.runner,
            self.default_runner.as_deref(),
            &pkg,
        )?;
        inputs.extend(runner_input);

        // The fixer's rewritten sources are written back in place. The output is
        // the same glob the `""` group stages, so it covers exactly what was
        // staged: a generated file is never staged, collected or written back.
        // The engine's in-place guard pairs it with that input by address. The
        // check gate writes nothing.
        let outputs = if self.check {
            vec![]
        } else {
            vec![Output {
                group: SRC_OUTPUT_GROUP.to_string(),
                paths: vec![TPath {
                    content: Content::Glob(format_output_pattern(pkg.as_str())),
                    codegen_tree: CodegenMode::InPlace {
                        write_on_failure: true,
                    },
                    collect: true,
                }],
            }]
        };

        let def = GoFormatDef {
            check: self.check,
            module_path: spec.module_path,
            run_go: spec.run_go,
            runner,
            deps,
        };
        let hash = def_hash(self.kind(), &req.target_spec.addr, &def);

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
        let pkg_dir = &req.sandbox_pkg_dir;
        let def = req.request.target.def_de::<GoFormatDef>();
        let runner = super::runner::runner_ref(&req.request, def.runner.as_ref());
        let (bin, env) = govet_bin_and_config(&req, &def.deps)?;
        let files = def.deps.staged_paths(&req, "")?;
        if files.is_empty() {
            return Ok(ManagedRunResponse::default());
        }
        let mut args = vec![OsString::from("-format")];
        if def.check {
            args.push(OsString::from("-check"));
        }
        if !def.module_path.is_empty() {
            args.push(OsString::from(format!("-heph-module={}", def.module_path)));
        }
        if !def.run_go.is_empty() {
            args.push(OsString::from(format!("-heph-run-go={}", def.run_go)));
        }
        args.push(arg_file(pkg_dir, &files)?);

        // A non-zero exit is not an error here: the outcome reads the code.
        let output = run_captured(
            std::path::Path::new(&bin),
            args,
            &env,
            pkg_dir,
            ProcessGroup::Inherit,
            runner,
            ctoken,
        )
        .await
        .context("wait for heph-govet -format")?;
        let mut log = ToolLog::new(&mut req.request);
        let res = if def.check {
            check_outcome(&mut log, &output).await
        } else {
            // The rewritten sources are collected from the declared in_place
            // outputs.
            format_outcome(&mut log, &output).await
        };
        echo_failure(&mut req, res).await
    }
}

/// Best-effort basename for a sandbox path, for a readable failure message.
fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

// ---------------------------------------------------------------------------
// Provider-facing spec builders
// ---------------------------------------------------------------------------

use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hplugin::provider::TargetSpec;

/// Parameters shared by both format spec builders.
pub struct FormatParams<'a> {
    pub addr: Addr,
    /// `build` addr of the `heph-govet` binary (host factors).
    pub govet_addr: &'a Addr,
    /// The address of `.golangci.yml`, for the `config` dep group. `None` means
    /// the gofmt default.
    pub config_addr: Option<&'a Addr>,
    /// The package's module path (gci's `localmodule`).
    pub module_path: &'a str,
    /// golangci-lint's `run.go` default from go.mod (gofumpt's language
    /// version), as the lint targets get it.
    pub run_go: &'a str,
}

/// The config both format specs share: the deps, the module path and `run.go`.
fn base_config(p: &FormatParams) -> HashMap<String, Value> {
    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert(
        "deps".to_string(),
        Value::Map(base_deps(p).into_iter().collect()),
    );
    config.insert(
        "module_path".to_string(),
        Value::String(p.module_path.to_string()),
    );
    config.insert("run_go".to_string(), Value::String(p.run_go.to_string()));
    config
}

fn base_deps(p: &FormatParams) -> BTreeMap<String, Value> {
    let str_one = |a: &Addr| Value::List(vec![Value::String(a.format())]);
    let mut deps: BTreeMap<String, Value> = BTreeMap::new();
    deps.insert(
        String::new(),
        str_one(&format_sources_addr(p.addr.package.as_str())),
    );
    deps.insert(GOVET_TOOL_GROUP.to_string(), str_one(p.govet_addr));
    if let Some(cfg) = p.config_addr {
        deps.insert("config".to_string(), str_one(cfg));
    }
    deps
}

/// Build the `format` (`go_format`) spec: reformats + rewrites in place.
pub fn build_format_spec(p: FormatParams) -> TargetSpec {
    let config = base_config(&p);
    TargetSpec {
        addr: p.addr,
        driver: listed::DRIVER_FORMAT.to_string(),
        config,
        // The plain `format` target is the fixer: it rewrites sources. So it has
        // the plain labels `go-format` and `format`, and also `fix`. The
        // `format-check` target checks without rewriting.
        labels: listed::owned(listed::FORMAT),
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

/// Build the `format-check` (`go_format_check`) gate spec: fails on unformatted
/// files.
pub fn build_format_check_spec(p: FormatParams) -> TargetSpec {
    let config = base_config(&p);
    TargetSpec {
        addr: p.addr,
        driver: listed::DRIVER_FORMAT_CHECK.to_string(),
        config,
        // The read-only checker (`format-check`): `go-format-check` among go
        // targets, `format-check` across every language.
        labels: listed::owned(listed::FORMAT_CHECK),
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htpkg::PkgBuf;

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

    fn output(code: i32, stdout: &str, stderr: &str) -> std::process::Output {
        std::process::Output {
            status: std::os::unix::process::ExitStatusExt::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    /// A `log_capture` host's log, and its two writers to read back.
    fn captured() -> (
        ToolLog<'static>,
        crate::plugingo::tool_log::test_support::Shared,
        crate::plugingo::tool_log::test_support::Shared,
    ) {
        use crate::plugingo::tool_log::test_support::Shared;
        let (out, err) = (Shared::default(), Shared::default());
        let log = ToolLog::Captured(hdriver_support::run_log::RunLog::captured(
            Some(out.writer()),
            Some(err.writer()),
        ));
        (log, out, err)
    }

    /// On exit 1 of `-format -check`, the file list is the check's answer: it is
    /// in the error, never in the log, and stderr is logged. On exit 2 the tool
    /// failed: both streams are logged, and under `log_capture` the error
    /// carries no log path.
    #[tokio::test]
    async fn check_keeps_the_file_list_out_of_the_log() {
        let (mut log, out, err) = captured();
        let e = check_outcome(&mut log, &output(1, "/s/pkg/a.go\n/s/pkg/b.go\n", "note\n"))
            .await
            .expect_err("exit 1 fails the check");
        let msg = format!("{e:#}");
        assert!(msg.contains("2 file(s) need formatting"), "{msg}");
        assert!(msg.contains("  a.go") && msg.contains("  b.go"), "{msg}");
        assert_eq!(out.text(), "", "the file list is data, never the log");
        assert_eq!(err.text(), "note\n");

        let (mut log, out, err) = captured();
        let e = check_outcome(&mut log, &output(2, "partial\n", "panic: boom\n"))
            .await
            .expect_err("exit 2 is the tool failing");
        assert!(
            hplugin::error::failure_log(&e).is_none(),
            "no path under log_capture"
        );
        assert!(format!("{e:#}").contains("heph-govet -format -check failed"));
        assert_eq!(
            out.text(),
            "partial\n",
            "a failed tool has no answer: both streams"
        );
        assert_eq!(err.text(), "panic: boom\n");

        let (mut log, out, err) = captured();
        check_outcome(&mut log, &output(0, "", "ok\n"))
            .await
            .expect("exit 0 passes");
        assert_eq!((out.text().as_str(), err.text().as_str()), ("", "ok\n"));
    }

    /// `-format` prints only diagnostics: on success both streams are logged
    /// under `log_capture`.
    #[tokio::test]
    async fn format_logs_both_streams() {
        let (mut log, out, err) = captured();
        format_outcome(&mut log, &output(0, "rewrote a.go\n", "warn\n"))
            .await
            .expect("format");
        assert_eq!(out.text(), "rewrote a.go\n");
        assert_eq!(err.text(), "warn\n");
    }

    /// On an older host, a success or an exit 1 logs nothing. A failed tool
    /// writes the target's own `log.txt` and returns it.
    #[tokio::test]
    async fn an_older_host_keeps_its_own_log_of_a_failure_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("log.txt");
        let mut log = ToolLog::OwnFile(path.clone());
        format_outcome(&mut log, &output(0, "rewrote\n", "warn\n"))
            .await
            .expect("format");
        check_outcome(&mut log, &output(1, "/s/a.go\n", ""))
            .await
            .expect_err("exit 1");
        assert!(
            !path.exists(),
            "no log of a success or of the check's answer"
        );

        let e = check_outcome(&mut log, &output(2, "partial\n", "panic\n"))
            .await
            .expect_err("exit 2");
        assert!(
            hplugin::error::failure_log(&e).is_some(),
            "the own log is returned"
        );
        let text = std::fs::read_to_string(&path).expect("log.txt");
        assert!(text.contains("partial") && text.contains("panic"), "{text}");
    }

    fn params<'a>(g: &'a Addr, cfg: Option<&'a Addr>) -> FormatParams<'a> {
        FormatParams {
            addr: addr("format"),
            govet_addr: g,
            config_addr: cfg,
            module_path: "example.com/m",
            run_go: "go1.24",
        }
    }

    /// A format target stages its sources, heph-govet and the config, and no
    /// toolchain. The module path and `run.go` reach the def, and its hash, as
    /// values.
    #[tokio::test]
    async fn format_stages_no_toolchain_and_keys_on_the_module() {
        let cfg = Addr::new(
            PkgBuf::from(""),
            ".golangci.yml".to_string(),
            Default::default(),
        );
        let def = parse_fix(build_format_spec(params(&govet(), Some(&cfg)))).await;
        let mut staged: Vec<String> = def.inputs.iter().map(|i| i.r#ref.r#ref.format()).collect();
        staged.sort_unstable();
        let mut want = vec![
            format_sources_addr("mylib").format(),
            govet().format(),
            cfg.format(),
        ];
        want.sort_unstable();
        assert_eq!(staged, want, "sources, heph-govet and the config only");

        let raw = def.def_de::<GoFormatDef>();
        assert_eq!(raw.module_path, "example.com/m");
        assert_eq!(raw.run_go, "go1.24");

        let govet = govet();
        let mut other = params(&govet, Some(&cfg));
        other.module_path = "example.com/other";
        let moved = parse_fix(build_format_spec(other)).await;
        assert_ne!(def.hash, moved.hash, "the module path keys the target");
    }

    /// The plugin's `runner:` config-yaml option reaches a generated target.
    /// Nothing populates the `runner` spec field for provider-generated Go
    /// targets, so the option is the only path to a non-host runner here.
    #[tokio::test]
    async fn the_format_driver_default_runner_reaches_the_parsed_inputs() {
        let ct = hcore::hasync::StdCancellationToken::new();
        let def = GoFormatDriver::fix()
            .with_default_runner(Some("//tools/devenv:runner".to_string()))
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: std::sync::Arc::new(build_format_spec(params(&govet(), None))),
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
        assert_eq!(
            input.origin,
            hplugin::driver::targetdef::InputOrigin::Runner,
            "a failure of it names the `runner` option"
        );
    }

    /// The plugin's `runner:` config-yaml option reaches a generated target.
    /// Nothing populates the `runner` spec field for provider-generated Go
    /// targets, so the option is the only path to a non-host runner here.
    #[tokio::test]
    async fn the_format_check_driver_default_runner_reaches_the_parsed_inputs() {
        let ct = hcore::hasync::StdCancellationToken::new();
        let def = GoFormatDriver::check()
            .with_default_runner(Some("//tools/devenv:runner".to_string()))
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: std::sync::Arc::new(build_format_check_spec(params(
                        &govet(),
                        None,
                    ))),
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

    async fn parse_fix(spec: TargetSpec) -> TargetDef {
        let ct = hcore::hasync::StdCancellationToken::new();
        GoFormatDriver::fix()
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: std::sync::Arc::new(spec),
                },
                &ct,
            )
            .await
            .expect("parse")
            .target_def
    }

    /// The def hash is part of every `format` / `format-check` cache key, and
    /// moving it invalidates every one of them. It must not depend on how the
    /// sources are declared: one fs glob and one `Glob` output give the same
    /// hash as one `file` and one `FilePath` per source. So a package whose
    /// source set is unchanged keeps hitting its older entry.
    #[tokio::test]
    async fn def_hash_did_not_move_with_the_glob_sources() {
        let fix = parse_fix(build_format_spec(params(&govet(), None))).await;
        // The hash at `GO_FORMAT_FORMAT_VERSION` 2.
        assert_eq!(String::from_utf8_lossy(&fix.hash), "88e465b3236a1567");

        let ct = hcore::hasync::StdCancellationToken::new();
        let check = GoFormatDriver::check()
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: std::sync::Arc::new(build_format_check_spec(params(
                        &govet(),
                        None,
                    ))),
                },
                &ct,
            )
            .await
            .expect("parse")
            .target_def;
        assert_eq!(String::from_utf8_lossy(&check.hash), "2453c02064267d78");
    }

    /// The fix driver's one `in_place` output is the same glob its `""` group
    /// stages. The engine's in-place guard and fixpoint check need this to pair
    /// the input with the output.
    #[tokio::test]
    async fn fix_output_is_the_staged_glob() {
        let spec = build_format_spec(params(&govet(), None));
        let def = parse_fix(spec).await;

        let [output] = def.outputs.as_slice() else {
            panic!("expected one output, got {:?}", def.outputs.len());
        };
        let [path] = output.paths.as_slice() else {
            panic!("expected one output path, got {}", output.paths.len());
        };
        assert!(
            matches!(&path.content, Content::Glob(p) if p == "mylib/*.go"),
            "{:?}",
            path.content
        );
        assert_eq!(
            path.codegen_tree,
            CodegenMode::InPlace {
                write_on_failure: true
            }
        );

        let sources: Vec<String> = def
            .inputs
            .iter()
            .filter(|i| i.origin_id == crate::plugingo::deps::dep_origin(""))
            .map(|i| i.r#ref.r#ref.format())
            .collect();
        assert_eq!(sources, vec![format_sources_addr("mylib").format()]);
    }

    /// Adversarial packages: every wax metacharacter (`? * $ : < > ( ) [ ] { } ,`)
    /// and `\`, which `wax::escape` leaves alone, must match itself, and only
    /// the trailing `*.go` may stay a wildcard.
    #[test]
    fn format_sources_pattern_escapes_the_package() {
        assert_eq!(format_sources_pattern(""), "*.go");
        assert_eq!(format_sources_pattern("a/b"), "a/b/*.go");
        assert_eq!(
            format_sources_pattern("we[i]rd/{x}<y>"),
            r"we\[i\]rd/\{x\}\<y\>/*.go"
        );
        assert_eq!(format_sources_pattern(r"back\slash"), r"back\\slash/*.go");
        assert_eq!(
            format_sources_pattern("a?b*c$d:e(f),g"),
            r"a\?b\*c\$d\:e\(f\)\,g/*.go"
        );

        // The escaped pattern is a valid wax glob that matches the literal
        // package's sources and nothing that only its unescaped form would.
        for pkg in ["we[i]rd/{x}<y>", "a?b*c$d:e(f),g", "plain"] {
            let pattern = format_sources_pattern(pkg);
            let glob = wax::Glob::new(&pattern)
                .unwrap_or_else(|e| panic!("{pattern:?} must compile: {e}"));
            use wax::Program as _;
            assert!(
                glob.is_match(format!("{pkg}/a.go").as_str()),
                "{pattern:?} must match {pkg}/a.go"
            );
            assert!(
                !glob.is_match(format!("{pkg}/sub/a.go").as_str()),
                "{pattern:?} must not reach a subpackage"
            );
            assert!(
                !glob.is_match(format!("{pkg}/a.txt").as_str()),
                "{pattern:?} must match only .go files"
            );
        }
        let pattern = format_sources_pattern("we[i]rd");
        let glob = wax::Glob::new(&pattern).expect("compile");
        use wax::Program as _;
        assert!(
            !glob.is_match("wei/a.go"),
            "`[i]` must be a literal, not a character class"
        );

        // Known limitation: wax 0.7 cannot express a literal `\`. Its literal
        // parser accepts `\` only before a metacharacter, and its character
        // classes exclude `\` too. So a package path with a `\` cannot be
        // globbed, and its `format` target fails when the fs glob is parsed. Go
        // itself refuses `\` in an import path. When a wax release accepts it,
        // this assertion fails, and the limitation can be removed.
        let pattern = format_sources_pattern(r"back\slash");
        assert!(
            wax::Glob::new(&pattern).is_err(),
            "wax now compiles {pattern:?}: a `\\` package can be globbed, close the gap"
        );
    }

    /// The fix output is the collector's glob for the package's sources. It maps
    /// back to exactly the fs glob the `""` group stages, so the in-place guard
    /// pairs them. This also holds for a package with metacharacters, which the
    /// two dialects spell differently.
    #[test]
    fn format_output_pairs_with_the_sources_glob() {
        for pkg in ["", "mylib", "app/[slug]", "a?b*c$d:e(f),g"] {
            let output = format_output_pattern(pkg);
            assert_eq!(
                hbuiltins::pluginfs::output_fs_addr(&Content::Glob(output.clone()))
                    .expect("translatable"),
                format_sources_addr(pkg),
                "{pkg}"
            );
            if pkg.is_empty() {
                continue;
            }
            let glob = glob::Pattern::new(&output).expect("compile");
            assert!(glob.matches(&format!("{pkg}/a.go")), "{output} must match");
        }
        assert_eq!(format_output_pattern("mylib"), "mylib/*.go");
    }

    fn dep_groups(s: &TargetSpec) -> Vec<String> {
        match s.config.get("deps").unwrap() {
            Value::Map(m) => m.keys().cloned().collect(),
            _ => panic!("deps not a map"),
        }
    }

    /// The labels are split as for lint. The fixer (`format`) has the plain
    /// `go-format`/`format` labels and `fix`. The read-only checker
    /// (`format-check`) has `go-format-check`/`format-check` and never `fix`.
    #[test]
    fn check_and_fix_labels_separate_checking_from_fixing() {
        let g = govet();
        let check = build_format_check_spec(params(&g, None));
        assert_eq!(check.labels, vec!["go-format-check", "format-check"]);

        let fix = build_format_spec(params(&g, None));
        assert_eq!(fix.labels, vec!["go-format", "format", "fix"]);
        assert!(
            !check.labels.contains(&"fix".to_string()),
            "a `--label fix` sweep must not pick up the read-only checker"
        );
    }

    #[test]
    fn fix_driver_name_and_outputs() {
        let g = govet();
        let s = build_format_spec(params(&g, None));
        assert_eq!(s.driver, "go.format");
        // The outputs are the driver's, derived from the package at parse
        // (see `fix_output_is_the_staged_glob`), not a list the spec carries.
        assert!(!s.config.contains_key("out"));
        assert!(dep_groups(&s).contains(&"govet_tool".to_string()));
    }

    #[test]
    fn check_driver_name_no_outputs() {
        let g = govet();
        let s = build_format_check_spec(params(&g, None));
        assert_eq!(s.driver, "go.format_check");
        assert!(!s.config.contains_key("out"));
    }

    #[test]
    fn config_group_present_only_with_config_addr() {
        let g = govet();
        assert!(
            !dep_groups(&build_format_check_spec(params(&g, None))).contains(&"config".to_string())
        );
        let cfg = Addr::new(
            PkgBuf::from(""),
            ".golangci.yml".to_string(),
            Default::default(),
        );
        assert!(
            dep_groups(&build_format_check_spec(params(&g, Some(&cfg))))
                .contains(&"config".to_string())
        );
    }

    #[test]
    fn basename_extracts_last_segment() {
        assert_eq!(basename("/a/b/c.go"), "c.go");
        assert_eq!(basename("c.go"), "c.go");
    }

    /// A staged input of dep group `group` whose list file names `file`.
    fn staged_one(
        dir: &std::path::Path,
        group: &str,
        file: &std::path::Path,
    ) -> hdriver_support::driver_managed::ManagedRunInput {
        let origin = crate::plugingo::deps::dep_origin(group);
        let list = dir.join(format!("{}.list", origin.replace('|', "_")));
        std::fs::write(&list, format!("{}\n", file.display())).expect("write list");
        hdriver_support::driver_managed::ManagedRunInput {
            input: hplugin::driver::RunInput {
                artifact: hplugin::driver::inputartifact::InputArtifact {
                    r#type: hplugin::driver::inputartifact::Type::Dep,
                    origin_id: origin.clone(),
                    // Never read: the lookup goes through the list file.
                    content: Arc::new(hcore::hartifactcontent::FileContent::new("unused")),
                },
                hash: Default::default(),
                origin_id: origin,
                source_addr: hmodel::htaddr::parse_addr("//dep:x").expect("addr"),
                filters: vec![],
                annotations: Default::default(),
            },
            list_path: Some(list.into()),
            unpack_root: std::path::PathBuf::new(),
            stage: None,
        }
    }

    /// `driver`'s run of `def` against a fake heph-govet that records its
    /// argv, one per line, and exits 0.
    async fn run_argv(driver: GoFormatDriver, def: &TargetDef) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let pkg = dir.path().join("ws").join("mylib");
        std::fs::create_dir_all(&pkg).expect("mkdir pkg");
        let argv = dir.path().join("argv.txt");
        let bin = dir.path().join("heph-govet");
        // Shell builtins only: the tool runs with no PATH.
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\n",
                argv.display()
            ),
        )
        .expect("write fake");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let src = pkg.join("a.go");
        std::fs::write(&src, "package mylib\n").expect("write source");

        let id = "t".to_string();
        let req = ManagedRunRequest {
            request: hplugin::driver::RunRequest::new(&id, def, dir.path()),
            sandbox_dir: dir.path().to_path_buf(),
            sandbox_ws_dir: dir.path().join("ws"),
            sandbox_pkg_dir: pkg,
            inputs: vec![
                staged_one(dir.path(), GOVET_TOOL_GROUP, &bin),
                staged_one(dir.path(), "", &src),
            ],
        };
        let ct = hcore::hasync::StdCancellationToken::new();
        driver.run(req, &ct).await.expect("run");
        std::fs::read_to_string(&argv)
            .expect("argv.txt")
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// `run()` gives heph-govet the def's module path (gci's `localmodule`) and
    /// `run.go` (gofumpt's language version). It leaves out the flag of a value
    /// that the def does not have.
    #[tokio::test]
    async fn run_passes_the_module_and_run_go_to_heph_govet() {
        let g = govet();
        let fix = parse_fix(build_format_spec(params(&g, None))).await;
        let argv = run_argv(GoFormatDriver::fix(), &fix).await;
        assert_eq!(
            argv[..3],
            [
                "-format",
                "-heph-module=example.com/m",
                "-heph-run-go=go1.24"
            ],
            "{argv:?}"
        );
        assert!(argv[3].starts_with('@'), "the file list: {argv:?}");
        assert_eq!(argv.len(), 4, "{argv:?}");

        let ct = hcore::hasync::StdCancellationToken::new();
        let check = GoFormatDriver::check()
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(build_format_check_spec(params(&g, None))),
                },
                &ct,
            )
            .await
            .expect("parse")
            .target_def;
        let argv = run_argv(GoFormatDriver::check(), &check).await;
        assert_eq!(
            argv[..4],
            [
                "-format",
                "-check",
                "-heph-module=example.com/m",
                "-heph-run-go=go1.24"
            ],
            "{argv:?}"
        );

        let mut bare = params(&g, None);
        bare.module_path = "";
        bare.run_go = "";
        let bare = parse_fix(build_format_spec(bare)).await;
        let argv = run_argv(GoFormatDriver::fix(), &bare).await;
        assert!(
            !argv.iter().any(|a| a.starts_with("-heph-")),
            "no value, no flag: {argv:?}"
        );
    }
}
