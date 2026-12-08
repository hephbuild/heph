#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The host toolchain and the launcher probe, end to end: how often each runs,
//! what keys them, and what they leave in the cache
//! (`docs/GO_TOOLCHAIN.md`; spec "The Go toolchain is a tool", D23 to D36).
//!
//! Every test counts runs instead of trusting that something was cached. The
//! counting is done by [`Fake`]: a GOROOT whose `bin/go` is a script that
//! appends its argv to a log before running the real host `go`, a host `go`
//! wrapper that tags its own runs, and an exec runner prefix that tags every
//! command it runs. A run that the cache was supposed to skip shows up as a
//! line in that log.

mod common;

use anyhow::Context as _;
use common::require_go;
use hcore::fsutil::TempDir;
use heph::engine::driver_managed::ManagedDriver as _;
use heph::engine::{OutputMatcher, PluginParts, ResultOptions};
use heph::htaddr::{Addr, parse_addr};
use heph::pluginbuildfile;
use heph::pluginexec;
use htestkit::{RemoteCache, Workspace, WorkspaceBuilder};
use plugin_go::plugingo;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The exact argv the toolchain probe and the host toolchain run (D30's
/// script execs `go env GOROOT GOVERSION`).
const PROBE_ARGS: &str = "env GOROOT GOVERSION";

/// A counting stand-in for the host's Go, in a tempdir of its own that outlives
/// every workspace of a test.
///
/// - `root/` is a GOROOT: every entry of the real one linked in, except `bin/`,
///   whose `go` is a script. It logs `goroot <argv>`, answers the probe's
///   `env GOROOT GOVERSION` itself (so the reported `GOVERSION` is whatever
///   [`set_goversion`](Self::set_goversion) last wrote, and `GOROOT` follows
///   go's own rule: the environment's if set, else its own root), and execs
///   the real `go` for everything else, with `GOROOT` pointing at `root/`.
/// - `host/go` is what the host toolchain finds: it logs `host <argv>` and
///   execs `root/bin/go` quietly, so the log tells a host toolchain run from a
///   probe.
/// - `runner.sh` is an exec runner prefix: it logs `runner <argv>` and runs it.
struct Fake {
    dir: TempDir,
    real_goversion: String,
}

impl Fake {
    fn new() -> anyhow::Result<Self> {
        let out = std::process::Command::new("go")
            .args(["env", "GOROOT", "GOVERSION"])
            .env_remove("GOROOT")
            .output()
            .context("run `go env GOROOT GOVERSION` on the host")?;
        anyhow::ensure!(out.status.success(), "host `go env` failed: {out:?}");
        let stdout = String::from_utf8(out.stdout)?;
        let mut lines = stdout.lines();
        let (Some(real_goroot), Some(real_goversion)) = (lines.next(), lines.next()) else {
            anyhow::bail!("host `go env GOROOT GOVERSION` printed {stdout:?}");
        };
        let real_goroot = PathBuf::from(real_goroot);
        let dir = hcore::fsutil::tempdir()?;
        let fake = Self {
            dir,
            real_goversion: real_goversion.to_string(),
        };

        let root = fake.root();
        std::fs::create_dir_all(root.join("bin"))?;
        for entry in std::fs::read_dir(&real_goroot)
            .with_context(|| format!("read {}", real_goroot.display()))?
        {
            let entry = entry?;
            if entry.file_name() == "bin" {
                continue;
            }
            std::os::unix::fs::symlink(entry.path(), root.join(entry.file_name()))?;
        }
        std::os::unix::fs::symlink(real_goroot.join("bin/gofmt"), root.join("bin/gofmt"))?;
        fake.set_goversion(&fake.real_goversion)?;

        let log = fake.log();
        let q = |p: &Path| sh_quote(&p.display().to_string());
        script(
            &root.join("bin/go"),
            &format!(
                r#"if [ -z "$HEPH_E2E_QUIET" ]; then echo "goroot $*" >> {log}; fi
if [ "$*" = "{PROBE_ARGS}" ]; then
  if [ -e {broken} ]; then echo 'heph-e2e: this go refuses to be probed' >&2; exit 3; fi
  while [ -e {hold} ]; do /bin/sleep 0.05; done
  if [ -n "$GOROOT" ]; then r="$GOROOT"; elif [ -e {report} ]; then read -r r < {report}; else r={root}; fi
  read -r v < {version}
  echo "$r"
  echo "$v"
  exit 0
fi
if [ -z "$GOROOT" ]; then GOROOT={root}; export GOROOT; fi
exec {real} "$@""#,
                log = q(&log),
                broken = q(&fake.broken_flag()),
                hold = q(&fake.hold_flag()),
                report = q(&fake.report_file()),
                root = q(&root),
                version = q(&fake.version_file()),
                real = q(&real_goroot.join("bin/go")),
            ),
        )?;
        script(
            &fake.host_dir().join("go"),
            &format!(
                "echo \"host $*\" >> {log}\nHEPH_E2E_QUIET=1\nexport HEPH_E2E_QUIET\nexec {go} \"$@\"",
                log = q(&log),
                go = q(&root.join("bin/go")),
            ),
        )?;
        script(
            &fake.runner_sh(),
            &format!("echo \"runner $*\" >> {log}\nexec \"$@\"", log = q(&log)),
        )?;
        Ok(fake)
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("root")
    }

    fn host_dir(&self) -> PathBuf {
        self.dir.path().join("host")
    }

    fn runner_sh(&self) -> PathBuf {
        self.dir.path().join("runner.sh")
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("log")
    }

    fn broken_flag(&self) -> PathBuf {
        self.dir.path().join("broken")
    }

    fn hold_flag(&self) -> PathBuf {
        self.dir.path().join("hold")
    }

    /// When present, the GOROOT the probe reports instead of `root/`.
    fn report_file(&self) -> PathBuf {
        self.dir.path().join("report-goroot")
    }

    fn version_file(&self) -> PathBuf {
        self.dir.path().join("goversion")
    }

    fn set_goversion(&self, v: &str) -> anyhow::Result<()> {
        std::fs::write(self.version_file(), format!("{v}\n")).context("write the fake GOVERSION")
    }

    fn set_flag(&self, flag: &Path, on: bool) -> anyhow::Result<()> {
        if on {
            std::fs::write(flag, "")?;
        } else if flag.exists() {
            std::fs::remove_file(flag)?;
        }
        Ok(())
    }

    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(self.log())
            .map(|s| s.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// Host toolchain runs: the host `go` asked for GOROOT and GOVERSION.
    fn host_runs(&self) -> usize {
        let want = format!("host {PROBE_ARGS}");
        self.lines().iter().filter(|l| **l == want).count()
    }

    /// Launcher probes: the GOROOT's `go` asked for GOROOT and GOVERSION by
    /// anything but the host toolchain.
    fn probes(&self) -> usize {
        let want = format!("goroot {PROBE_ARGS}");
        self.lines().iter().filter(|l| **l == want).count()
    }

    /// Every other run of the GOROOT's `go`: a consumer (`go list`, `go tool
    /// compile`, the `std:install` prelude) at work.
    fn consumer_runs(&self) -> usize {
        let probe = format!("goroot {PROBE_ARGS}");
        self.lines()
            .iter()
            .filter(|l| l.starts_with("goroot ") && **l != probe)
            .count()
    }

    /// The body of a target-mode launcher: `bin/go` that runs this GOROOT's
    /// `go`. `variant` lands in a comment, to change its bytes and nothing else.
    fn launcher_script(&self, variant: &str) -> String {
        format!(
            "#!/bin/sh\n# heph-e2e launcher {variant}\nexec {} \"$@\"\n",
            sh_quote(&self.root().join("bin/go").display().to_string())
        )
    }

    /// A wrap runner's `runner.json`, logging through [`runner_sh`] and
    /// putting the host `go` on `PATH`, with `extra_env` on top.
    fn runner_json(&self, fingerprint: &str, extra_env: &[(&str, &str)]) -> String {
        let mut env = serde_json::Map::new();
        env.insert(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", self.host_dir().display()).into(),
        );
        for (k, v) in extra_env {
            env.insert((*k).to_string(), (*v).into());
        }
        serde_json::json!({
            "version": 1,
            "fingerprint": fingerprint,
            "runner": "wrap",
            "config": {
                "prefix": [self.runner_sh().display().to_string()],
                "env": env,
            },
        })
        .to_string()
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn script(path: &Path, body: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(path.parent().context("script parent")?)?;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n"))
        .with_context(|| format!("write {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// How a test's go plugin is configured.
#[derive(Debug, Clone)]
struct Opts {
    /// `gotool`: `host`, or a launcher target's address.
    gotool: String,
    /// The plugin's `runner:` option.
    runner: Option<String>,
    /// Where the host toolchain looks for `go` with no runner.
    host_path: PathBuf,
    remote: Option<String>,
}

impl Opts {
    fn host(fake: &Fake) -> Self {
        Self {
            gotool: common::HOST_GO.to_string(),
            runner: None,
            host_path: fake.host_dir(),
            remote: None,
        }
    }

    fn target(fake: &Fake) -> Self {
        Self {
            gotool: LAUNCHER.to_string(),
            ..Self::host(fake)
        }
    }

    fn runner(self, runner: &str) -> Self {
        Self {
            runner: Some(runner.to_string()),
            ..self
        }
    }

    fn remote(self, remote: &RemoteCache) -> Self {
        Self {
            remote: Some(remote.uri()),
            ..self
        }
    }
}

/// The target-mode toolchain every launcher test names.
const LAUNCHER: &str = "//tc:go";

/// A workspace standing up the go plugin as the cdylib does, except that its
/// host toolchain driver finds `go` in [`Opts::host_path`].
fn workspace(dir: TempDir, opts: &Opts) -> anyhow::Result<Workspace> {
    let mut b = WorkspaceBuilder::from_dir(dir);
    if let Some(uri) = &opts.remote {
        b = b.with_remote_cache(uri.clone());
    }
    let o = opts.clone();
    b.with_provider(|init| {
        Box::new(pluginbuildfile::Provider::new(
            init.root.to_path_buf(),
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })
    .with_plugin("go", move |init| {
        let provider = plugingo::Provider::with_config(
            init.root.to_path_buf(),
            plugingo::Config {
                go_version: o.gotool.clone(),
                runner: o.runner.clone(),
                ..Default::default()
            },
            init.runtime.clone(),
        )
        .context("plugingo provider")?;
        let parts = PluginParts::default()
            .with_functions(provider.functions())
            .with_provider(Box::new(provider));
        let host_path = o.host_path.clone().into_os_string();
        Ok(plugingo::managed_drivers(o.runner.clone())
            .into_iter()
            .map(|d| {
                let name = d
                    .config(hplugin::driver::ConfigRequest {})
                    .map(|c| c.name)
                    .unwrap_or_default();
                if name == "host_toolchain" {
                    Box::new(
                        plugingo::GoHostToolchainDriver::new()
                            .with_default_runner(o.runner.clone())
                            .with_host_path(host_path.clone()),
                    )
                } else {
                    d
                }
            })
            .fold(parts, PluginParts::with_managed_driver))
    })
    .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
    .with_managed_driver(Box::new(pluginexec::Driver::new_exec().with_host_path()))
    .build()
    .context("build the workspace")
}

/// The same workspace and home, under a new engine: heph run again.
fn reopen(ws: Workspace, opts: &Opts) -> anyhow::Result<Workspace> {
    let dir = ws.dir;
    drop(ws.engine);
    workspace(dir, opts)
}

/// Packages `lib` and `cmd` (which imports it), a non-Go package `notgo`, the
/// launcher toolchain `//tc:go`, and the `host` variant.
fn project(fake: &Fake) -> anyhow::Result<TempDir> {
    project_with_libs(fake, &["lib"])
}

/// [`project`] with one library package per name in `libs`, all imported by
/// `cmd`.
fn project_with_libs(fake: &Fake, libs: &[&str]) -> anyhow::Result<TempDir> {
    let dir = hcore::fsutil::tempdir()?;
    write_project(dir.path(), fake, libs)?;
    Ok(dir)
}

fn write_project(root: &Path, fake: &Fake, libs: &[&str]) -> anyhow::Result<()> {
    let w = |rel: &str, content: &str| -> anyhow::Result<()> {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().context("parent")?)?;
        std::fs::write(&p, content).with_context(|| format!("write {}", p.display()))
    };
    w("go.mod", "module example.com/htc\n\ngo 1.21\n")?;
    w(
        "BUILD",
        &format!(
            r#"provider_state(
    provider = "go",
    variants = {{"host": {{"goos": "{}", "goarch": "{}"}}}},
)
"#,
            hcore::htplatform::os(),
            hcore::htplatform::arch(),
        ),
    )?;
    let mut imports = String::new();
    let mut calls = String::new();
    for lib in libs {
        w(
            &format!("{lib}/{lib}.go"),
            &format!(
                "package {lib}\n\nfunc Name() string {{ return \"{lib}\" }}\n"
            ),
        )?;
        imports.push_str(&format!("\t\"example.com/htc/{lib}\"\n"));
        calls.push_str(&format!("\tprintln({lib}.Name())\n"));
    }
    w(
        "cmd/main.go",
        &format!("package main\n\nimport (\n{imports})\n\nfunc main() {{\n{calls}}}\n"),
    )?;
    w(
        "notgo/BUILD",
        "target(name = \"hello\", driver = \"bash\", run = \"echo hi > $OUT\", out = \"hello.txt\")\n",
    )?;
    write_launcher(root, fake, "a")?;
    write_runners(root, &[("runner", fake.runner_json("fp-1", &[]))])?;
    Ok(())
}

/// `tc/BUILD`: the launcher toolchain, its bytes varied by `variant`.
fn write_launcher(root: &Path, fake: &Fake, variant: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(root.join("tc"))?;
    std::fs::write(
        root.join("tc/BUILD"),
        format!(
            r#"target(
    name = "go",
    driver = "bash",
    run = """cat > $OUT <<'SCRIPT'
{}SCRIPT
chmod 755 $OUT""",
    out = "go",
)
"#,
            fake.launcher_script(variant)
        ),
    )
    .context("write tc/BUILD")
}

/// `rt/BUILD`: one wrap runner target per `(name, runner.json)`.
fn write_runners(root: &Path, runners: &[(&str, String)]) -> anyhow::Result<()> {
    std::fs::create_dir_all(root.join("rt"))?;
    let body: String = runners
        .iter()
        .map(|(name, json)| {
            format!(
                r#"target(
    name = "{name}",
    driver = "bash",
    run = """cat > $OUT <<'JSON'
{json}
JSON""",
    out = "runner.json",
)
"#
            )
        })
        .collect();
    std::fs::write(root.join("rt/BUILD"), body).context("write rt/BUILD")
}

fn probe_addr(tool: &str, runner: &str) -> Addr {
    Addr::new(
        heph::htpkg::PkgBuf::from("@heph/go/probe"),
        "goroot".to_string(),
        BTreeMap::from([
            ("tool".to_string(), tool.to_string()),
            ("runner".to_string(), runner.to_string()),
        ]),
    )
}

async fn hashin(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    Ok(ws
        .engine
        .clone()
        .meta(ws.engine.new_state(), &parse_addr(addr)?)
        .await?
        .hashin)
}

/// Build every address in one request, concurrently.
async fn run_in_one_request(ws: &Workspace, addrs: &[&str]) -> anyhow::Result<()> {
    let rs = ws.engine.new_state();
    let runs = addrs.iter().map(|a| {
        let e = Arc::clone(&ws.engine);
        let rs = Arc::clone(&rs);
        async move {
            let addr = parse_addr(a)?;
            e.result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
                .with_context(|| format!("build {a}"))
        }
    });
    for r in futures::future::join_all(runs).await {
        r?;
    }
    Ok(())
}

const BUILD_CMD: &str = "//cmd:build@v=host";

#[tokio::test]
async fn discover_addrs() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let ws = workspace(project(&fake)?, &Opts::host(&fake))?;
    use futures::TryStreamExt as _;
    let m = heph::htmatcher::Matcher::Package(heph::htpkg::PkgBuf::from("lib"));
    let all: Vec<String> = Arc::clone(&ws.engine)
        .query(ws.engine.new_state(), &m, heph::engine::Discovery::Complete)
        .map_ok(|a| a.format())
        .try_collect()
        .await?;
    eprintln!("lib targets: {all:#?}");
    ws.run(BUILD_CMD).await?;
    eprintln!("log: {:#?}", fake.lines());
    for e in walkdir(&ws.engine.home.join("stage")) {
        eprintln!("stage: {e}");
    }
    Ok(())
}

fn walkdir(p: &Path) -> Vec<String> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            out.push(e.path().display().to_string());
            if let Ok(rd2) = std::fs::read_dir(e.path()) {
                for e2 in rd2.flatten() {
                    out.push(e2.path().display().to_string());
                }
            }
        }
    }
    out
}
