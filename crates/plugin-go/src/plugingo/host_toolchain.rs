//! `go.host_toolchain`: `gotool = "host"` as a target.
//!
//! `//@heph/go/toolchain/host:go` probes `go env GOROOT GOVERSION` in the probe
//! environment, through the plugin's runner, and writes `bin/go`. That is a
//! launcher that `exec`s `<GOROOT>/bin/go` and records the probed GOVERSION on
//! one `# heph-goversion:` line. Its bytes name the host Go, so a moved or
//! upgraded host Go re-keys every consumer.
//!
//! Cached if and only if `parse` resolved a runner input. Under a runner, the
//! runner's fingerprint stands for its Go. With no runner, nothing in the key
//! does, so the target is never cached and runs once per request. The def hash is
//! a format version and the host platform, never the runner address.

use crate::plugingo::toolchain::{self, HostRegime, ProbedGo, ToolchainEventReason};
use anyhow::Context;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hmodel::htaddr::Addr;
use hplugin::driver::TargetAddr;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutputPath};
use hplugin::driver::targetdef::{CacheConfig, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse,
};
use hplugin::htspec::Spec;
use hplugin::provider::TargetSpec;
use std::collections::HashMap;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Bump when the launcher's bytes or how they are probed change.
const HOST_TOOLCHAIN_FORMAT_VERSION: u32 = 1;

/// The launcher, relative to the target's package.
const LAUNCHER: &str = "bin/go";

/// The spec of `//@heph/go/toolchain/host:go` on this machine. No `runner`:
/// the provider gives it the plugin's, as it does every Go target.
pub fn build_spec(addr: Addr, host_goos: &str, host_goarch: &str) -> TargetSpec {
    TargetSpec {
        addr,
        driver: toolchain::HOST_TOOLCHAIN_DRIVER.to_string(),
        config: HashMap::from([
            ("goos".to_string(), Value::String(host_goos.to_string())),
            ("goarch".to_string(), Value::String(host_goarch.to_string())),
        ]),
        labels: vec!["go-toolchain".to_string()],
        ..Default::default()
    }
}

/// `s` as one single-quoted shell word.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The launcher's bytes: an absolute shebang, the GOVERSION line once, and an
/// `exec` of the probed Go by absolute path, so it runs with an empty `PATH`.
pub(crate) fn launcher_script(probed: &ProbedGo) -> String {
    format!(
        "#!/bin/sh\n{marker}{version}\nexec {goroot}/bin/go \"$@\"\n",
        marker = crate::plugingo::toolchain_probe::GOVERSION_MARKER,
        version = probed.goversion,
        goroot = sh_quote(&probed.goroot),
    )
}

/// Config of a `go.host_toolchain` target.
#[derive(Spec)]
struct HostToolchainSpec {
    /// Host GOOS, folded into the def hash.
    #[spec(required)]
    goos: String,
    /// Host GOARCH, folded into the def hash.
    #[spec(required)]
    goarch: String,
    /// Exec runner the probe runs under, or `"local"`.
    runner: String,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct HostToolchainDef {
    goos: String,
    goarch: String,
    /// Not in the def hash: a runner's address must not key its consumers.
    runner: Option<TargetAddr>,
}

impl Hash for HostToolchainDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        HOST_TOOLCHAIN_FORMAT_VERSION.hash(state);
        self.goos.hash(state);
        self.goarch.hash(state);
    }
}

pub struct GoHostToolchainDriver {
    default_runner: Option<String>,
    /// The `PATH` a run with no runner finds `go` on. `None` reads this
    /// process's; a test hands one in rather than mutate the process's.
    host_path: Option<OsString>,
}

impl GoHostToolchainDriver {
    pub fn new() -> Self {
        Self {
            default_runner: None,
            host_path: None,
        }
    }

    /// The plugin's `runner:` option, for a target that names no runner.
    #[must_use]
    pub fn with_default_runner(mut self, runner: Option<String>) -> Self {
        self.default_runner = runner;
        self
    }

    /// Find `go` on `path` instead of this process's `PATH`, for a run with
    /// no runner. A test (here, or `plugingo-e2e`'s counting `go`) hands one
    /// in rather than mutate the process's environment.
    #[must_use]
    pub fn with_host_path(mut self, path: OsString) -> Self {
        self.host_path = Some(path);
        self
    }

    /// The host `go` on heph's own `PATH`, as an absolute path. The stat walk
    /// runs on the blocking pool, off the async worker.
    async fn find_host_go(&self) -> anyhow::Result<PathBuf> {
        let path = self
            .host_path
            .clone()
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        hcore::blocking::run(move || find_go_on(&path)).await
    }
}

/// The first executable file named `go` in an absolute directory of `path`.
/// A relative or empty entry is skipped: it would resolve against heph's
/// working directory, and the probe's answer would name a path that means
/// something else from any other directory.
fn find_go_on(path: &std::ffi::OsStr) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("go"))
        .find(|cand| {
            std::fs::metadata(cand)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .context(
            "`gotool: \"host\"` found no executable `go` in an absolute directory on heph's \
             PATH: install Go there, run under a `runner` that provides one, or pin a toolchain \
             with `gotool: \"<version>\"`",
        )
}

impl Default for GoHostToolchainDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ManagedDriver for GoHostToolchainDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "host_toolchain".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        HostToolchainSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let pkg = addr.package.clone();
        let spec = HostToolchainSpec::from(&req.target_spec.config)
            .context("parse go.host_toolchain config")?;
        let (runner, runner_input) = crate::plugingo::runner::parse_runner_with_default(
            &spec.runner,
            self.default_runner.as_deref(),
            &pkg,
        )?;
        // Only a runner's fingerprint tells the key which Go this is.
        let cache = if runner_input.is_some() {
            CacheConfig::on(true)
        } else {
            CacheConfig::off()
        };
        let def = HostToolchainDef {
            goos: spec.goos,
            goarch: spec.goarch,
            runner,
        };
        let hash = crate::plugingo::parse_util::def_hash("go_host_toolchain", addr, &def);
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs: runner_input.into_iter().collect(),
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![OutputPath {
                        content: Content::FilePath(crate::plugingo::parse_util::pkg_path(
                            pkg.as_str(),
                            LAUNCHER,
                        )),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                cache,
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
        let def = req.request.target.def_de::<HostToolchainDef>();
        let addr = req.request.target.addr.format();
        let regime = HostRegime::of(def.runner.as_ref());
        let runner_name = def
            .runner
            .as_ref()
            .map_or_else(|| "local".to_string(), |r| r.r#ref.format());
        // With no runner, `go` comes from heph's own PATH. Under one, a bare `go`
        // is resolved on the runner's PATH.
        let go = match &def.runner {
            None => self.find_host_go().await?,
            Some(_) => PathBuf::from("go"),
        };
        toolchain::toolchain_probe_event(
            &addr,
            &addr,
            match regime {
                HostRegime::Uncached => ToolchainEventReason::PerRequestHost,
                HostRegime::RunnerFingerprint => ToolchainEventReason::ProbeCacheMiss,
            },
            Some(regime),
        );
        let runner = crate::plugingo::runner::runner_ref(&req.request, def.runner.as_ref());
        let probed = toolchain::probe_go_env(&go, &req.sandbox_dir, runner, ctoken)
            .await
            .with_context(|| {
                format!(
                    "{addr} ({}): probe the host Go under runner {runner_name}",
                    regime.as_str()
                )
            })?;
        write_launcher(&req.sandbox_pkg_dir.join(LAUNCHER), &probed)
            .await
            .with_context(|| format!("{addr}: write the launcher"))?;
        Ok(ManagedRunResponse::default())
    }
}

async fn write_launcher(path: &Path, probed: &ProbedGo) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("create {}", dir.display()))?;
    }
    tokio::fs::write(path, launcher_script(probed))
        .await
        .with_context(|| format!("write {}", path.display()))?;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .await
        .with_context(|| format!("chmod {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugingo::toolchain_probe::tests::{counting_go, runs, script};
    use hcore::hasync::StdCancellationToken;

    fn spec(runner: Option<&str>) -> TargetSpec {
        let mut s = build_spec(toolchain::host_toolchain_addr(), "linux", "amd64");
        if let Some(r) = runner {
            s.config
                .insert("runner".to_string(), Value::String(r.to_string()));
        }
        s
    }

    async fn parse(driver: &dyn ManagedDriver, s: TargetSpec) -> TargetDef {
        driver
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(s),
                },
                &StdCancellationToken::new(),
            )
            .await
            .expect("parse")
            .target_def
    }

    /// A declared `resources` lands on the def and keys nothing.
    #[tokio::test]
    async fn declared_resources_reach_the_def_and_not_the_hash() {
        let d = GoHostToolchainDriver::new();
        let plain = parse(&d, spec(None)).await;
        assert!(plain.resources.is_empty(), "undeclared: the engine default");
        let mut s = spec(None);
        s.config.insert(
            "resources".to_string(),
            Value::Map(HashMap::from([("cpu".to_string(), Value::Int(2))])),
        );
        let declared = parse(&d, s).await;
        assert_eq!(declared.resources.declared("cpu"), Some("2"));
        assert_eq!(declared.hash, plain.hash);
    }

    async fn run(
        driver: &GoHostToolchainDriver,
        def: &TargetDef,
        dir: &Path,
        request_id: &str,
    ) -> anyhow::Result<String> {
        let id = request_id.to_string();
        let sandbox = dir.join("sandbox");
        let pkg_dir = sandbox.join("ws").join("@heph/go/toolchain/host");
        std::fs::create_dir_all(&pkg_dir).expect("mkdir");
        let req = ManagedRunRequest {
            request: hplugin::driver::RunRequest::new(&id, def, &sandbox),
            sandbox_dir: sandbox.clone(),
            sandbox_ws_dir: sandbox.join("ws"),
            sandbox_pkg_dir: pkg_dir.clone(),
            inputs: vec![],
        };
        driver.run(req, &StdCancellationToken::new()).await?;
        Ok(std::fs::read_to_string(pkg_dir.join(LAUNCHER)).expect("launcher written"))
    }

    /// A host PATH holding one counting `go` reporting `goroot`, `version`.
    fn host_go(dir: &Path, goroot: &str, version: &str) -> OsString {
        let bin = dir.join("hostbin");
        counting_go(
            &bin.join("go"),
            dir,
            &format!("printf '%s\\n' {} '{version}'", sh_quote(goroot)),
        );
        bin.into_os_string()
    }

    #[tokio::test]
    async fn launcher_records_goversion_once() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let goroot = "/opt/go root's";
        let driver =
            GoHostToolchainDriver::new().with_host_path(host_go(dir.path(), goroot, "go1.99.1"));
        let def = parse(&driver, spec(None)).await;
        let text = run(&driver, &def, dir.path(), "once").await.expect("run");
        assert_eq!(text.matches("# heph-goversion:").count(), 1, "{text}");
        assert_eq!(
            crate::plugingo::toolchain_probe::parse_goversion_marker(text.as_bytes())
                .expect("marker"),
            Some("go1.99.1".to_string())
        );
        assert!(text.starts_with("#!/bin/sh\n"), "{text}");
        assert!(
            text.contains(r#"exec '/opt/go root'\''s'/bin/go "$@""#),
            "GOROOT is shell-quoted: {text}"
        );
        assert_eq!(runs(dir.path()), 1);
    }

    /// The launcher runs with an empty `PATH`: absolute shebang, absolute exec.
    #[tokio::test]
    async fn launcher_runs_with_an_empty_path() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let goroot = dir.path().join("goroot");
        script(&goroot.join("bin/go"), r#"printf 'ran %s\n' "$1""#);
        let launcher = dir.path().join("launcher");
        std::fs::write(
            &launcher,
            launcher_script(&ProbedGo {
                goroot: goroot.display().to_string(),
                goversion: "go1.2".to_string(),
            }),
        )
        .expect("write");
        std::fs::set_permissions(
            &launcher,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .expect("chmod");
        let out = std::process::Command::new(&launcher)
            .arg("version")
            .env_clear()
            .output()
            .expect("run launcher");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ran version\n");
    }

    /// The target is cached only if `parse` resolved a runner input, and `local`
    /// is no runner. The runner's address is in no def hash. The plugin's runner
    /// is the default of this driver and of the toolchain probe.
    #[tokio::test]
    async fn cache_follows_the_resolved_runner() {
        let plain = GoHostToolchainDriver::new();
        let defaulted =
            GoHostToolchainDriver::new().with_default_runner(Some("//tools/a:runner".to_string()));

        let none = parse(&plain, spec(None)).await;
        assert!(!none.cache.enabled, "no runner: never cached");
        let local = parse(&defaulted, spec(Some("local"))).await;
        assert!(!local.cache.enabled, "`local` is no runner");
        assert!(local.inputs.is_empty());

        let a = parse(&defaulted, spec(None)).await;
        assert!(
            a.cache.enabled && a.cache.remote_enabled,
            "a runner: cached, remotely too"
        );
        let b = parse(&plain, spec(Some("//tools/b:runner"))).await;
        assert!(b.cache.enabled);
        assert_eq!(a.hash, b.hash, "the runner address is in no def hash");
        assert_eq!(a.hash, none.hash);
        let mut other = spec(None);
        other
            .config
            .insert("goarch".to_string(), Value::String("arm64".to_string()));
        assert_ne!(parse(&plain, other).await.hash, none.hash);

        // The plugin's runner reaches both drivers as their default.
        for d in crate::plugingo::managed_drivers(Some("//tools/a:runner".to_string())) {
            let name = d.config(ConfigRequest {}).expect("config").name;
            if name == "host_toolchain" {
                assert!(parse(d.as_ref(), spec(None)).await.cache.enabled);
            }
            if name == "toolchain_probe" {
                let mut s = crate::plugingo::toolchain_probe::build_spec(
                    &crate::plugingo::toolchain_probe::probe_addr(
                        &toolchain::host_toolchain_addr(),
                        None,
                    ),
                )
                .expect("probe spec");
                s.config.remove("runner");
                let def = parse(d.as_ref(), s).await;
                assert!(
                    def.inputs
                        .iter()
                        .any(|i| i.origin_id == crate::plugingo::runner::RUNNER_ORIGIN),
                    "the probe takes the plugin's runner by default"
                );
            }
        }
        for driver in [
            toolchain::HOST_TOOLCHAIN_DRIVER,
            crate::plugingo::toolchain_probe::PROBE_DRIVER,
        ] {
            assert!(
                crate::plugingo::provider::RUNNER_AWARE_DRIVERS.contains(&driver),
                "{driver}"
            );
        }
    }

    /// A runner that resolves a bare `go` on a `PATH` of its own and exports a
    /// `GOROOT` (devenv's `languages.go` does).
    struct Env {
        request_id: String,
        path: OsString,
    }

    #[async_trait]
    impl hexecrunner::RunnerHost for Env {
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
            mut rewrite: hexecrunner::SpecRewrite,
            _tty: bool,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<hexecrunner::PrepareOutcome> {
            rewrite.env.insert(0, ("PATH".into(), self.path.clone()));
            rewrite.env.insert(0, ("GOROOT".into(), "/exported".into()));
            Ok(hexecrunner::PrepareOutcome {
                rewrite,
                supplies_environment: true,
            })
        }
    }

    /// Under a runner the launcher names the runner's Go, and heph's own PATH is
    /// never consulted.
    #[tokio::test]
    async fn probes_through_the_runner() {
        const REQ: &str = "req-host-toolchain-runner";
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let runner_path = host_go(dir.path(), "/runner/goroot", "go1.50.0");
        hexecrunner::install_host(Arc::new(Env {
            request_id: REQ.to_string(),
            path: runner_path,
        }));
        let driver = GoHostToolchainDriver::new()
            .with_host_path(OsString::from("/nonexistent"))
            .with_default_runner(Some("//tools/devenv:runner".to_string()));
        let def = parse(&driver, spec(None)).await;
        let text = run(&driver, &def, dir.path(), REQ).await.expect("run");
        assert!(text.contains("exec '/runner/goroot'/bin/go"), "{text}");
        assert!(text.contains("# heph-goversion: go1.50.0"), "{text}");
        assert_eq!(runs(dir.path()), 1);
    }

    #[tokio::test]
    async fn no_go_on_path_names_the_fix() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let driver = GoHostToolchainDriver::new().with_host_path(OsString::from("/nonexistent"));
        let def = parse(&driver, spec(None)).await;
        let err = run(&driver, &def, dir.path(), "nogo")
            .await
            .expect_err("no go");
        assert!(format!("{err:#}").contains("gotool"), "{err:#}");
    }

    /// A `go` file in `dir` with `mode`.
    fn write_go(dir: &Path, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(dir).expect("mkdir");
        let go = dir.join("go");
        std::fs::write(&go, "#!/bin/sh\n").expect("write go");
        std::fs::set_permissions(&go, std::fs::Permissions::from_mode(mode)).expect("chmod");
        go
    }

    /// A relative or empty `PATH` entry would resolve against heph's working
    /// directory, so it is skipped even when it holds an executable `go`.
    #[test]
    fn find_go_on_skips_relative_and_empty_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        // The tempdir spelled relative to this process's working directory
        // (`getcwd`, so physical, and `..` walks it back to `/`): a relative
        // entry that really does hold an executable `go`.
        let cwd = std::env::current_dir().expect("cwd");
        let mut rel: PathBuf = cwd
            .components()
            .skip(1)
            .map(|_| std::path::Component::ParentDir)
            .collect();
        rel.push(dir.path().strip_prefix("/").expect("absolute tempdir"));
        let rel_go = write_go(&dir.path().join("rel"), 0o755);
        assert!(
            rel.join("rel/go").is_file() && rel_go.is_file(),
            "{} names the tempdir's go",
            rel.display()
        );
        let abs = write_go(&dir.path().join("abs"), 0o755);

        let path = std::env::join_paths([PathBuf::new(), rel.join("rel"), dir.path().join("abs")])
            .expect("PATH");
        assert_eq!(find_go_on(&path).expect("absolute go"), abs);

        let only_relative = std::env::join_paths([PathBuf::new(), rel.join("rel")]).expect("PATH");
        let err = find_go_on(&only_relative).expect_err("relative only");
        assert!(format!("{err:#}").contains("absolute directory"), "{err:#}");
    }

    /// A `go` without an executable bit is not a `go` to run: the walk goes on
    /// to the next directory, and fails when there is none.
    #[test]
    fn find_go_on_skips_a_non_executable_go() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_go(&dir.path().join("a"), 0o644);
        let b = write_go(&dir.path().join("b"), 0o755);

        let path =
            std::env::join_paths([dir.path().join("a"), dir.path().join("b")]).expect("PATH");
        assert_eq!(find_go_on(&path).expect("executable go"), b);

        let err = find_go_on(dir.path().join("a").as_os_str()).expect_err("not executable");
        assert!(format!("{err:#}").contains("executable `go`"), "{err:#}");
    }
}
