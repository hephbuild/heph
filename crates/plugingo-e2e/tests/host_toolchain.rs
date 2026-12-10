#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The host toolchain and the launcher probe, end to end: how often each runs,
//! what keys them, and what they leave in the cache
//! (`docs/GO_TOOLCHAIN.md`; spec "The Go toolchain is a tool", D23 to D36).
//!
//! Every test counts runs instead of trusting that something was cached. The
//! counting is done by [`Fake`]: `go` scripts that append their argv to a log
//! and `exec` the real host `go`, and an exec runner prefix that logs every
//! command it runs. A run that the cache was supposed to skip shows up as a
//! line in that log.

mod common;

use anyhow::Context as _;
use common::require_go;
use hcore::events::CacheOutcomeKind;
use hcore::fsutil::TempDir;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::{Discovery, OutputMatcher, PluginParts, ResultOptions};
use heph::htaddr::{Addr, parse_addr};
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use heph::pluginbuildfile;
use heph::pluginexec;
use htestkit::{RemoteCache, Workspace, WorkspaceBuilder};
use plugin_go::plugingo;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The argv the toolchain probe and the host toolchain run (D30's script
/// execs `go env GOROOT GOVERSION`).
const PROBE_ARGS: &str = "env GOROOT GOVERSION";

/// A counting stand-in for the host's Go, in a tempdir of its own that outlives
/// every workspace of a test. Every script `exec`s the real host `go`, so the
/// GOROOT a build sees is the real one.
///
/// - `host/go` is what the host toolchain finds: it logs `host <argv>`.
/// - `goroot/bin/go` is what a target-mode launcher runs: it logs
///   `goroot <argv>`.
/// - With [`set_goversion`](Self::set_goversion), both answer the probe's
///   `env GOROOT GOVERSION` themselves: GOROOT `goroot/` and that version. The
///   host launcher then execs `goroot/bin/go`, which reports the same, so the
///   launcher probe's GOVERSION check (D36) holds. Nothing but the probe works
///   in that GOROOT: use it only for input hashes, never to build.
/// - [`set_probe_goroot`](Self::set_probe_goroot) moves the GOROOT that answer
///   names.
/// - [`hold`](Self::hold) makes the probe's `env GOROOT GOVERSION` wait, once
///   it has logged, until [`release`](Self::release);
///   [`break_probe`](Self::break_probe) makes it fail with [`BROKEN_STDERR`].
/// - `runner.sh` is an exec runner prefix: it logs `runner <argv>` and runs it.
struct Fake {
    dir: TempDir,
    /// What the host's real `go` reports as GOROOT.
    real_goroot: String,
}

/// What a broken fake prints on stderr when probed.
const BROKEN_STDERR: &str = "heph-e2e fake go is broken";

impl Fake {
    fn new() -> anyhow::Result<Self> {
        let out = std::process::Command::new("go")
            .args(["env", "GOROOT"])
            .env_remove("GOROOT")
            .output()
            .context("run `go env GOROOT` on the host")?;
        anyhow::ensure!(out.status.success(), "host `go env` failed: {out:?}");
        let real_goroot = String::from_utf8(out.stdout)?.trim().to_string();
        let real_go = Path::new(&real_goroot).join("bin/go");
        // A target sees no host directory on `PATH`: the hold loop names
        // `sleep` by its path.
        let sleep = ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .find(|p| Path::new(p).exists())
            .context("no sleep binary on this host")?;
        let fake = Self {
            dir: hcore::fsutil::tempdir()?,
            real_goroot,
        };

        let q = |p: &Path| sh_quote(&p.display().to_string());
        let counting = |tag: &str| {
            format!(
                r#"echo "{tag} $*" >> {log}
if [ "$*" = "{PROBE_ARGS}" ]; then
  if [ -e {hold} ]; then
    : > {held}
    while [ -e {hold} ]; do {sleep} 0.05; done
  fi
  if [ -e {broken} ]; then
    echo "{BROKEN_STDERR}" >&2
    exit 3
  fi
  if [ -e {version} ]; then
    if [ -e {probe_goroot} ]; then read -r g < {probe_goroot}; echo "$g"; else echo {goroot}; fi
    read -r v < {version}
    echo "$v"
    exit 0
  fi
fi
exec {real} "$@""#,
                log = q(&fake.log()),
                hold = q(&fake.flag("hold")),
                held = q(&fake.flag("held")),
                broken = q(&fake.flag("broken")),
                version = q(&fake.version_file()),
                probe_goroot = q(&fake.flag("probe_goroot")),
                goroot = q(&fake.goroot()),
                real = q(&real_go),
            )
        };
        script(&fake.host_dir().join("go"), &counting("host"))?;
        script(&fake.goroot().join("bin/go"), &counting("goroot"))?;
        script(
            &fake.runner_sh(),
            &format!(
                "echo \"runner $*\" >> {log}\nexec \"$@\"",
                log = q(&fake.log())
            ),
        )?;
        Ok(fake)
    }

    fn goroot(&self) -> PathBuf {
        self.dir.path().join("goroot")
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

    fn version_file(&self) -> PathBuf {
        self.dir.path().join("goversion")
    }

    /// From now on the probe reports `v`, and GOROOT `goroot/`.
    fn set_goversion(&self, v: &str) -> anyhow::Result<()> {
        std::fs::write(self.version_file(), format!("{v}\n")).context("write the fake GOVERSION")
    }

    /// A file under the fake's dir whose existence (or content) steers it.
    fn flag(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// With [`set_goversion`](Self::set_goversion), the probe reports GOROOT
    /// `p` instead of `goroot/`.
    fn set_probe_goroot(&self, p: &Path) -> anyhow::Result<()> {
        std::fs::write(self.flag("probe_goroot"), format!("{}\n", p.display()))
            .context("write the fake probe GOROOT")
    }

    fn break_probe(&self) -> anyhow::Result<()> {
        std::fs::write(self.flag("broken"), "").context("break the fake")
    }

    fn fix_probe(&self) -> anyhow::Result<()> {
        std::fs::remove_file(self.flag("broken")).context("fix the fake")
    }

    fn hold(&self) -> anyhow::Result<()> {
        std::fs::write(self.flag("hold"), "").context("hold the fake")
    }

    fn release(&self) -> anyhow::Result<()> {
        match std::fs::remove_file(self.flag("hold")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).context("release the fake")
            }
            _ => Ok(()),
        }
    }

    /// Wait until a held probe is waiting for [`release`](Self::release).
    async fn wait_held(&self) -> anyhow::Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !self.flag("held").exists() {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "the probe never started: {:#?}",
                self.lines()
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok(())
    }

    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(self.log())
            .map(|s| s.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// Host toolchain runs, under a runner or not: the host `go` asked for
    /// GOROOT and GOVERSION.
    fn host_runs(&self) -> usize {
        let want = format!("host {PROBE_ARGS}");
        self.lines().iter().filter(|l| **l == want).count()
    }

    /// Target-mode launcher probes: `goroot/bin/go` asked for GOROOT and
    /// GOVERSION.
    fn probes(&self) -> usize {
        let want = format!("goroot {PROBE_ARGS}");
        self.lines().iter().filter(|l| **l == want).count()
    }

    /// Probes run through the runner, as `(host toolchain, launcher probe)`.
    /// Both run `/bin/sh -c '… env GOROOT GOVERSION' <go>`: the host
    /// toolchain's `<go>` is a bare `go`, the probe's the staged launcher.
    fn runner_probes(&self) -> (usize, usize) {
        let lines = self.lines();
        let all: Vec<_> = lines
            .iter()
            .filter(|l| l.starts_with("runner /bin/sh -c ") && l.contains(PROBE_ARGS))
            .collect();
        let host_n = all.iter().filter(|l| l.ends_with(" go")).count();
        (host_n, all.len() - host_n)
    }

    /// The body of a target-mode launcher: `bin/go` that runs `goroot/bin/go`.
    /// `variant` lands in a comment, to change its bytes and nothing else.
    fn launcher_script(&self, variant: &str) -> String {
        format!(
            "#!/bin/sh\n# heph-e2e launcher {variant}\nexec {} \"$@\"\n",
            sh_quote(&self.goroot().join("bin/go").display().to_string())
        )
    }

    /// A wrap runner's `runner.json`, logging through [`runner_sh`] and
    /// putting the host `go` on `PATH`.
    fn runner_json(&self, fingerprint: &str) -> String {
        self.runner_json_env(fingerprint, BTreeMap::new())
    }

    /// [`runner_json`](Self::runner_json), also exporting `GOROOT=goroot`, as
    /// devenv's `languages.go` does (D30).
    fn runner_json_exporting_goroot(&self, fingerprint: &str, goroot: &str) -> String {
        self.runner_json_env(
            fingerprint,
            BTreeMap::from([("GOROOT".to_string(), goroot.to_string())]),
        )
    }

    fn runner_json_env(&self, fingerprint: &str, mut env: BTreeMap<String, String>) -> String {
        env.insert(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", self.host_dir().display()),
        );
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
    /// A remote cache's URI ([`htestkit::RemoteCache::uri`]).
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

    fn remote(self, remote: &RemoteCache) -> Self {
        Self {
            remote: Some(remote.uri()),
            ..self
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
}

/// The target-mode toolchain every launcher test names.
const LAUNCHER: &str = "//tc:go";

/// The host toolchain target (D5).
const HOST_TOOLCHAIN: &str = "//@heph/go/toolchain/host:go";

/// A workspace standing up the go plugin as the cdylib does, except that its
/// host toolchain driver finds `go` in [`Opts::host_path`].
fn workspace(dir: TempDir, opts: &Opts) -> anyhow::Result<Workspace> {
    let o = opts.clone();
    let builder = match &opts.remote {
        Some(uri) => WorkspaceBuilder::from_dir(dir).with_remote_cache(uri.clone()),
        None => WorkspaceBuilder::from_dir(dir),
    };
    builder
        .with_provider(|init| {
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
            &format!("package {lib}\n\nfunc Name() string {{ return \"{lib}\" }}\n"),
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
    write_runners(root, &[("runner", fake.runner_json("fp-1"))])?;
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

/// `//@heph/go/probe:goroot@tool=<tool>,runner=<runner>` (D29).
fn probe_addr(tool: &str, runner: &str) -> String {
    Addr::new(
        PkgBuf::from("@heph/go/probe"),
        "goroot".to_string(),
        BTreeMap::from([
            ("tool".to_string(), tool.to_string()),
            ("runner".to_string(), runner.to_string()),
        ]),
    )
    .format()
}

/// `pkg`'s `go list` target in the `host` variant: the cheapest consumer of
/// the toolchain and its probe, with no std build.
fn golist(pkg: &str) -> String {
    format!("//{pkg}:_golist@v=host,vp=\"\"")
}

async fn hashin(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    Ok(ws
        .engine
        .clone()
        .meta(ws.engine.new_state(), &parse_addr(addr)?)
        .await
        .with_context(|| format!("hashin of {addr}"))?
        .hashin)
}

/// Build every address in one request, concurrently, and return the request's
/// events once its background work has drained.
async fn run_in_one_request(ws: &Workspace, addrs: &[&str]) -> anyhow::Result<Vec<BuildEvent>> {
    let (events, mut errors) = run_collecting(ws, addrs).await;
    match errors.drain(..).next() {
        Some(e) => Err(e),
        None => Ok(events),
    }
}

/// [`run_in_one_request`], keeping the events of a request that failed: its
/// events and each failed address's error.
async fn run_collecting(ws: &Workspace, addrs: &[&str]) -> (Vec<BuildEvent>, Vec<anyhow::Error>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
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
    let results = futures::future::join_all(runs).await;
    drain(rs).await;
    let errors = results.into_iter().filter_map(Result::err).collect();
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    (events, errors)
}

/// The errors `addr`'s `ResultEnd` events carried.
fn result_errors(events: &[BuildEvent], addr: &str) -> anyhow::Result<Vec<String>> {
    let want = parse_addr(addr)?;
    Ok(events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::ResultEnd {
                addr,
                error: Some(error),
                ..
            } if *addr == want => Some(error.clone()),
            _ => None,
        })
        .collect())
}

async fn drain(rs: Arc<heph::engine::request_state::RequestState>) {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    let bg = rs.bg_pending();
    drop(rs);
    let deadline = Instant::now() + Duration::from_secs(10);
    while bg.load(Ordering::Acquire) > 0 {
        assert!(Instant::now() < deadline, "background upload never drained");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The cache outcomes `addr` had in `events`.
fn outcomes(events: &[BuildEvent], addr: &str) -> anyhow::Result<Vec<CacheOutcomeKind>> {
    let want = parse_addr(addr)?.format();
    Ok(events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::CacheOutcome { addr, outcome, .. } if *addr == want => Some(*outcome),
            _ => None,
        })
        .collect())
}

/// Every address with a cache outcome in `events`, for a failure message.
fn outcome_addrs(events: &[BuildEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::CacheOutcome { addr, .. } => Some(addr.as_str()),
            _ => None,
        })
        .collect()
}

/// Stage entries (`<home>/stage/<group>/<hash>`) of the host toolchain. Empty
/// when FUSE serves the stage instead.
fn host_toolchain_stage_entries(ws: &Workspace) -> Vec<PathBuf> {
    let Ok(groups) = std::fs::read_dir(ws.engine.home.join("stage")) else {
        return vec![];
    };
    groups
        .flatten()
        .filter(|g| {
            let name = g.file_name().to_string_lossy().into_owned();
            name.contains("toolchain") && name.contains("host")
        })
        .flat_map(|g| std::fs::read_dir(g.path()).into_iter().flatten().flatten())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// I5 / D26: with no runner the host toolchain runs again on the next request,
/// but its launcher's bytes are the same, so every consumer is a cache hit.
#[tokio::test]
async fn host_toolchain_second_build_is_a_cache_hit() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let opts = Opts::host(&fake);
    let ws = workspace(project(&fake)?, &opts)?;
    let lib = golist("lib");
    let probe = probe_addr(HOST_TOOLCHAIN, "local");

    let cold = run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(outcomes(&cold, &lib)?, [CacheOutcomeKind::Miss], "cold");
    assert_eq!(fake.host_runs(), 1, "cold: {:#?}", fake.lines());

    let warm = run_in_one_request(&ws, &[&lib, &probe]).await?;
    for a in [&lib, &probe] {
        assert_eq!(
            outcomes(&warm, a)?,
            [CacheOutcomeKind::LocalHit],
            "warm {a}: {:#?}",
            outcome_addrs(&warm)
        );
    }
    assert_eq!(
        fake.host_runs(),
        2,
        "the host toolchain runs once per request"
    );

    // Another heph process: the same.
    let ws = reopen(ws, &opts)?;
    let again = run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(
        outcomes(&again, &lib)?,
        [CacheOutcomeKind::LocalHit],
        "reopened"
    );
    assert_eq!(fake.host_runs(), 3);
    Ok(())
}

/// I5: N consumers in one request share one host toolchain run; a request
/// that reaches no Go package runs it zero times; two requests leave at most
/// one stage entry.
#[tokio::test]
async fn host_toolchain_runs_once_per_request() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let ws = workspace(
        project_with_libs(&fake, &["a", "b", "c"])?,
        &Opts::host(&fake),
    )?;

    // A query and a build that reach no Go package.
    use futures::TryStreamExt as _;
    let found: Vec<Addr> = Arc::clone(&ws.engine)
        .query(
            ws.engine.new_state(),
            &Matcher::Package(PkgBuf::from("notgo")),
            Discovery::Complete,
        )
        .try_collect()
        .await?;
    assert!(
        found.iter().any(|a| a.format() == "//notgo:hello"),
        "{found:?}"
    );
    run_in_one_request(&ws, &["//notgo:hello"]).await?;
    assert_eq!(fake.host_runs(), 0, "no Go package, no toolchain run");

    let consumers = [golist("a"), golist("b"), golist("c"), golist("cmd")];
    let consumers: Vec<&str> = consumers.iter().map(String::as_str).collect();
    run_in_one_request(&ws, &consumers).await?;
    assert_eq!(fake.host_runs(), 1, "{:#?}", fake.lines());

    run_in_one_request(&ws, &consumers).await?;
    assert_eq!(fake.host_runs(), 2, "{:#?}", fake.lines());

    let entries = host_toolchain_stage_entries(&ws);
    // Both requests' launchers have the same bytes: one entry, or none under
    // FUSE.
    assert!(entries.len() <= 1, "{entries:#?}");
    Ok(())
}

/// I5 end to end: a host Go reporting another GOVERSION moves every consumer's
/// input hash, not only the launcher's bytes.
#[tokio::test]
async fn host_toolchain_change_rekeys_consumers() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let ws = workspace(project(&fake)?, &Opts::host(&fake))?;
    let consumers = [golist("lib"), golist("cmd")];

    fake.set_goversion("go1.98.0")?;
    let mut before = vec![];
    for c in &consumers {
        before.push(hashin(&ws, c).await?);
    }
    fake.set_goversion("go1.99.0")?;
    for (c, old) in consumers.iter().zip(&before) {
        let new = hashin(&ws, c).await?;
        assert_ne!(&new, old, "{c}: a changed host Go must re-key it");
    }
    // The same Go again: back to the first keys, so the move is the version.
    fake.set_goversion("go1.98.0")?;
    for (c, old) in consumers.iter().zip(&before) {
        assert_eq!(&hashin(&ws, c).await?, old, "{c}");
    }
    Ok(())
}

/// D23 / D28: a second heph process on a warm launcher build runs no probe.
#[tokio::test]
async fn launcher_probe_is_cached_across_processes() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let opts = Opts::target(&fake);
    let ws = workspace(project(&fake)?, &opts)?;
    let lib = golist("lib");

    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.probes(), 1, "cold: {:#?}", fake.lines());
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.probes(), 1, "second request");

    let ws = reopen(ws, &opts)?;
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.probes(), 1, "second process: {:#?}", fake.lines());

    // Asked for directly, the probe is a local hit too.
    let probe = probe_addr(LAUNCHER, "local");
    let events = run_in_one_request(&ws, &[&probe]).await?;
    assert_eq!(
        outcomes(&events, &probe)?,
        [CacheOutcomeKind::LocalHit],
        "{:#?}",
        outcome_addrs(&events)
    );
    assert_eq!(fake.probes(), 1);
    Ok(())
}

/// I4's key: another launcher, or another runner fingerprint, probes again.
#[tokio::test]
async fn launcher_probe_rekeys_on_runner_and_launcher() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let opts = Opts::target(&fake);
    let ws = workspace(project(&fake)?, &opts)?;
    let root = ws.dir.path().to_path_buf();
    let lib = golist("lib");

    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.probes(), 1, "cold");

    write_launcher(&root, &fake, "b")?;
    let ws = reopen(ws, &opts)?;
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.probes(), 2, "another launcher");

    let opts = opts.runner("//rt:runner");
    let ws = reopen(ws, &opts)?;
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.probes(), 3, "under a runner");
    assert_eq!(fake.runner_probes(), (0, 1), "{:#?}", fake.lines());
    let ws = reopen(ws, &opts)?;
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.probes(), 3, "the same runner, warm");

    write_runners(&root, &[("runner", fake.runner_json("fp-2"))])?;
    let ws = reopen(ws, &opts)?;
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.probes(), 4, "another fingerprint");
    assert_eq!(fake.runner_probes(), (0, 2));
    Ok(())
}

/// D26: under a runner the host toolchain is cached by the runner's
/// fingerprint, not its address; `runner: "local"` is no runner (D31).
#[tokio::test]
async fn host_toolchain_under_runner_is_cached_by_fingerprint() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let opts = Opts::host(&fake).runner("//rt:runner");
    let ws = workspace(project(&fake)?, &opts)?;
    let root = ws.dir.path().to_path_buf();
    let lib = golist("lib");

    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.runner_probes(), (1, 1), "cold: {:#?}", fake.lines());
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.runner_probes(), (1, 1), "second request: no probe");
    let ws = reopen(ws, &opts)?;
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.runner_probes(), (1, 1), "second process: no probe");

    write_runners(&root, &[("runner", fake.runner_json("fp-2"))])?;
    let ws = reopen(ws, &opts)?;
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.runner_probes(), (2, 2), "another fingerprint");

    // The same runner.json under another address shares the entries.
    write_runners(
        &root,
        &[
            ("runner", fake.runner_json("fp-2")),
            ("other", fake.runner_json("fp-2")),
        ],
    )?;
    let opts = Opts::host(&fake).runner("//rt:other");
    let ws = reopen(ws, &opts)?;
    let events = run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(
        fake.runner_probes(),
        (2, 2),
        "the same fingerprint at another address: {:#?}",
        fake.lines()
    );
    assert_eq!(
        outcomes(&events, HOST_TOOLCHAIN)?,
        [CacheOutcomeKind::LocalHit],
        "{:#?}",
        outcome_addrs(&events)
    );
    assert_eq!(fake.host_runs(), 2, "{:#?}", fake.lines());

    // `local` is no runner: uncached, once per request.
    let opts = Opts::host(&fake).runner("local");
    let ws = reopen(ws, &opts)?;
    run_in_one_request(&ws, &[&lib]).await?;
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.host_runs(), 4, "{:#?}", fake.lines());
    assert_eq!(
        fake.runner_probes(),
        (2, 2),
        "`local` runs nothing through the runner"
    );
    Ok(())
}

/// Build the probe at `addr` and return its record (D32).
async fn probe_record(ws: &Workspace, addr: &str) -> anyhow::Result<serde_json::Value> {
    let res = ws
        .run(addr)
        .await
        .with_context(|| format!("build {addr}"))?;
    let raw = htestkit::artifact_string(&res);
    serde_json::from_str(&raw).with_context(|| format!("{addr}'s record: {raw:?}"))
}

/// D27: consumers that miss together in one request share one probe run, even
/// while that probe is still running.
#[tokio::test]
async fn probe_runs_once_for_parallel_misses() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let ws = workspace(
        project_with_libs(&fake, &["a", "b", "c"])?,
        &Opts::target(&fake),
    )?;
    let consumers = [golist("a"), golist("b"), golist("c"), golist("cmd")];
    let consumer_refs: Vec<&str> = consumers.iter().map(String::as_str).collect();

    fake.hold()?;
    let (events, while_held) = tokio::join!(run_in_one_request(&ws, &consumer_refs), async {
        let held = fake.wait_held().await;
        // Give every other consumer time to reach the probe while it runs.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let n = fake.probes();
        fake.release()?;
        held.map(|()| n)
    });
    let events = events?;
    assert_eq!(while_held?, 1, "while held: {:#?}", fake.lines());
    for c in &consumers {
        assert_eq!(
            outcomes(&events, c)?,
            [CacheOutcomeKind::Miss],
            "{c}: {:#?}",
            outcome_addrs(&events)
        );
    }
    assert_eq!(fake.probes(), 1, "{:#?}", fake.lines());
    Ok(())
}

/// D27 / I4: a probe cancelled while a consumer waits on it leaves nothing in
/// the cache, neither the probe's entry nor the consumer's read of it, so the
/// next request on the same engine runs it again.
#[tokio::test]
async fn cancelled_probe_caches_nothing() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let ws = workspace(project(&fake)?, &Opts::target(&fake))?;
    let probe = probe_addr(LAUNCHER, "local");
    let lib = golist("lib");
    let addr = parse_addr(&lib)?;

    fake.hold()?;
    let rs = ws.engine.new_state();
    let engine = Arc::clone(&ws.engine);
    let ropts = ResultOptions::default();
    let run = engine.result_addr(Arc::clone(&rs), &addr, OutputMatcher::All, &ropts);
    let both = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        tokio::join!(run, async {
            let held = fake.wait_held().await;
            rs.ctoken().cancel();
            held
        })
    })
    .await;
    fake.release()?;
    let (res, held) = both.context("a cancelled probe never returned")?;
    held?;
    let res_err = res.map(drop).err();
    assert!(res_err.is_some(), "a cancelled build must not succeed");
    drop(rs);
    assert_eq!(fake.probes(), 1, "{:#?}", fake.lines());

    let events = run_in_one_request(&ws, &[&lib]).await?;
    for a in [&lib, &probe] {
        assert_eq!(
            outcomes(&events, a)?,
            [CacheOutcomeKind::Miss],
            "{a}: nothing was cached: {:#?}",
            outcome_addrs(&events)
        );
    }
    assert_eq!(fake.probes(), 2, "{:#?}", fake.lines());
    Ok(())
}

/// D30 / I7 under a runner: a runner exporting a bogus `GOROOT` changes
/// neither the probed GOROOT nor the one `std:install`'s prelude finds.
#[tokio::test]
async fn probe_unsets_goroot_inside_the_runner() -> anyhow::Result<()> {
    require_go!();
    const BOGUS: &str = "/heph-e2e/bogus/goroot";
    let fake = Fake::new()?;
    let dir = project(&fake)?;
    write_runners(
        dir.path(),
        &[(
            "bogus",
            fake.runner_json_exporting_goroot("fp-bogus", BOGUS),
        )],
    )?;
    // `std:install`'s prelude, verbatim, between two reads of `$GOROOT`.
    let mut run = vec!["echo \"$GOROOT\" > \"$OUT\"".to_string()];
    run.extend(plugingo::go_run_prelude());
    run.push("echo \"$GOROOT\" >> \"$OUT\"".to_string());
    std::fs::create_dir_all(dir.path().join("pre"))?;
    std::fs::write(
        dir.path().join("pre/BUILD"),
        format!(
            r#"target(
    name = "goroot",
    driver = "bash",
    runner = "//rt:bogus",
    tools = {{"go": ["{LAUNCHER}"]}},
    run = {},
    out = "goroot.txt",
)
"#,
            serde_json::to_string(&run)?
        ),
    )?;
    let ws = workspace(dir, &Opts::target(&fake).runner("//rt:bogus"))?;

    let record = probe_record(&ws, &probe_addr(LAUNCHER, "//rt:bogus")).await?;
    assert_eq!(record["shape"], "launcher", "{record}");
    assert_eq!(
        record["goroot"].as_str(),
        Some(fake.real_goroot.as_str()),
        "{record}"
    );
    assert_eq!(fake.runner_probes(), (0, 1), "{:#?}", fake.lines());

    let res = ws.run("//pre:goroot").await.context("build //pre:goroot")?;
    let seen = htestkit::artifact_string(&res);
    drop(res);
    let seen: Vec<&str> = seen.lines().collect();
    assert_eq!(
        seen,
        [BOGUS, fake.real_goroot.as_str()],
        "the runner exports GOROOT; the prelude finds the real one"
    );

    // A consumer under that runner builds with the probed GOROOT.
    let lib = golist("lib");
    run_in_one_request(&ws, &[&lib]).await?;
    assert_eq!(fake.probes(), 1, "{:#?}", fake.lines());
    Ok(())
}

/// D28 / D34: the probe never comes from a remote, and with no runner a
/// recorded GOROOT that vanished turns its hit into a miss.
#[tokio::test]
async fn probe_is_local_only_and_rechecks_its_goroot() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let remote = RemoteCache::new()?;
    let opts = Opts::target(&fake).remote(&remote);
    let probe = probe_addr(LAUNCHER, "local");
    // The probe reports a GOROOT the test can remove. Nothing builds with it:
    // only the probe itself is asked for.
    let first = fake.flag("goroot-first");
    let second = fake.flag("goroot-second");
    std::fs::create_dir_all(&first)?;
    std::fs::create_dir_all(&second)?;
    fake.set_goversion("go1.98.0")?;
    fake.set_probe_goroot(&first)?;

    let ws1 = workspace(project(&fake)?, &opts)?;
    let events = run_in_one_request(&ws1, &[&probe]).await?;
    assert_eq!(outcomes(&events, &probe)?, [CacheOutcomeKind::Miss]);
    assert_eq!(fake.probes(), 1);
    let key = hashin(&ws1, &probe).await?;

    // Another machine on the same remote: the launcher is pulled, the probe
    // runs again under the same key.
    let ws2 = workspace(project(&fake)?, &opts)?;
    let events = run_in_one_request(&ws2, &[&probe]).await?;
    assert_eq!(hashin(&ws2, &probe).await?, key, "the same probe key");
    assert_eq!(
        outcomes(&events, LAUNCHER)?,
        [CacheOutcomeKind::RemoteHit],
        "{:#?}",
        outcome_addrs(&events)
    );
    assert_eq!(
        outcomes(&events, &probe)?,
        [CacheOutcomeKind::Miss],
        "{:#?}",
        outcome_addrs(&events)
    );
    assert_eq!(fake.probes(), 2, "{:#?}", fake.lines());

    let events = run_in_one_request(&ws2, &[&probe]).await?;
    assert_eq!(outcomes(&events, &probe)?, [CacheOutcomeKind::LocalHit]);
    assert_eq!(fake.probes(), 2);

    // The recorded GOROOT vanishes (a Homebrew cleanup): the hit is stale.
    std::fs::remove_dir(&first)?;
    fake.set_probe_goroot(&second)?;
    let events = run_in_one_request(&ws2, &[&probe]).await?;
    assert_eq!(
        outcomes(&events, &probe)?,
        [CacheOutcomeKind::Miss],
        "a vanished GOROOT re-probes"
    );
    assert_eq!(fake.probes(), 3, "{:#?}", fake.lines());
    let record = probe_record(&ws2, &probe).await?;
    assert_eq!(
        record["goroot"].as_str(),
        Some(second.display().to_string().as_str()),
        "{record}"
    );
    assert_eq!(fake.probes(), 3, "the new entry is a hit");
    Ok(())
}

/// D25 / D33: a broken probe costs nothing while consumers hit; a consumer
/// that misses fails naming the probe and the toolchain, and caches nothing.
#[tokio::test]
async fn broken_probe_is_harmless_until_a_consumer_runs() -> anyhow::Result<()> {
    require_go!();
    let fake = Fake::new()?;
    let remote = RemoteCache::new()?;
    let opts = Opts::target(&fake).remote(&remote);
    let lib = golist("lib");
    let cmd = golist("cmd");
    let probe = probe_addr(LAUNCHER, "local");

    let ws1 = workspace(project(&fake)?, &opts)?;
    run_in_one_request(&ws1, &[&lib]).await?;
    assert_eq!(fake.probes(), 1);

    // A cold machine on the same remote, whose Go is broken.
    fake.break_probe()?;
    let ws2 = workspace(project(&fake)?, &opts)?;
    let events = run_in_one_request(&ws2, &[&lib]).await?;
    assert_eq!(
        outcomes(&events, &lib)?,
        [CacheOutcomeKind::RemoteHit],
        "{:#?}",
        outcome_addrs(&events)
    );
    assert_eq!(fake.probes(), 1, "a consumer hit runs no probe");

    let (events, errors) = run_collecting(&ws2, &[&cmd]).await;
    let [err] = errors.as_slice() else {
        panic!("a consumer miss over a broken probe fails: {errors:#?}");
    };
    // The consumer names the probe as the root; the probe's own failure names
    // itself, the toolchain and what `go env` said (D33).
    let msg = format!("{err:#}");
    assert!(msg.contains(probe.as_str()), "{msg}");
    let probe_errors = result_errors(&events, &probe)?;
    let [probe_err] = probe_errors.as_slice() else {
        panic!("one failure for {probe}: {probe_errors:#?}");
    };
    for want in [probe.as_str(), LAUNCHER, BROKEN_STDERR] {
        assert!(probe_err.contains(want), "{want:?} not in: {probe_err}");
    }
    assert_eq!(fake.probes(), 2, "{:#?}", fake.lines());

    fake.fix_probe()?;
    let (events, errors) = run_collecting(&ws2, &[&cmd]).await;
    assert!(
        errors.is_empty(),
        "the retry succeeds: {errors:#?}\nprobe: {:#?}\nlog: {:#?}",
        result_errors(&events, &probe)?,
        fake.lines()
    );
    assert_eq!(
        outcomes(&events, &cmd)?,
        [CacheOutcomeKind::Miss],
        "{:#?}",
        outcome_addrs(&events)
    );
    assert_eq!(fake.probes(), 3, "the failed probe cached nothing");
    Ok(())
}
