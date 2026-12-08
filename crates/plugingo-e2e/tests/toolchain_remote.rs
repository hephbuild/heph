//! The Go toolchain on a cold worker over a warm remote cache (go-toolchain-tool
//! spec, D25, D26, D36).
//!
//! Each test stands up two workers sharing one `file://` remote: a warm one
//! that builds and uploads, then a cold one (an empty local cache, the same
//! sources) that asks for the same binary. Nothing about the toolchain may run
//! or download on the cold worker unless a Go action runs there.
//!
//! What is counted, and how:
//! - **Every `go` invocation** goes through a script that logs its arguments
//!   to the [`Machine`]'s log before it `exec`s the real Go. The toolchain each
//!   mode stages (the pinned tree's `go/bin/go`, a target-mode launcher, the
//!   host launcher) ends in one of those scripts, so a Go action, a probe and
//!   the host toolchain's `go env` each leave a line.
//! - **The runner** is [`CountingRunner`], registered under its own name and
//!   named by a hand-written `runner.json`; it counts every `prepare`.
//! - **Toolchain bytes** are made measurable: the pinned tree carries a
//!   16 MiB incompressible support file, and the target-mode launcher a
//!   comment of the same weight `sh` never reads. A pull shows on
//!   `local_cache_bytes`.
//!
//! The pinned toolchain is a fixture, not a download: a provider registered
//! ahead of go's serves `//@heph/go/toolchain/<v>:go@arch=…,os=…` as a `bash` target
//! building that tree, shaped as the `go.toolchain` driver's (a `go` output
//! group, a `gofmt` one, the rest as `support_files`). The SDK URL has no
//! override, and a real download would make the warm worker fetch ~70 MB
//! from go.dev; what D25 is about is the consumers, which see the same shape
//! either way.

#![expect(
    clippy::panic_in_result_fn,
    reason = "a test asserts, and propagates set-up errors with `?`"
)]

mod common;

use anyhow::Context as _;
use common::{HERMETIC_GO, HOST_GO, fixture, require_go};
use hcore::fsutil::TempDir;
use heph::engine::PluginParts;
use heph::{pluginbuildfile, pluginexec, pluginhttp, pluginstatictarget};
use hexecrunner::SpecRewrite;
use hexecrunner::registry::{ExecRunner, RunnerCtx};
use htestkit::{RemoteCache, Workspace, WorkspaceBuilder};
use plugin_go::plugingo;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The binary every test builds: `with_dep`'s `cmd`, over its `lib`.
const BIN: &str = "//cmd:build@v=host";
/// The runner every Go target but `host_local`'s runs under.
const RUNNER: &str = "//tools:runner";
/// The target-mode toolchain.
const TARGET_GO: &str = "//tools:go";
/// The host toolchain target.
const HOST_TOOLCHAIN: &str = "//@heph/go/toolchain/host:go";
/// Weight of the pinned tree's fake support file and of the target-mode
/// launcher's padding. A cold worker that pulled either has at least this
/// much more in its local cache than one that did not.
const PAYLOAD: usize = 16 << 20;
/// `go env` as the host toolchain and the probe ask it (D30).
const PROBE_ARGS: &str = "env GOROOT GOVERSION";

/// The [`Machine`] script each mode's toolchain ends in, by the tag it logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    /// `go` on the host toolchain's `PATH`: what `gotool: "host"` probes.
    Host,
    /// The Go a launcher (host or target mode) `exec`s.
    Launcher,
    /// The pinned tree's `go/bin/go`.
    Tree,
}

impl Tag {
    fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Launcher => "launcher",
            Self::Tree => "tree",
        }
    }
}

/// The Go installation two workers share, as the same absolute paths on two
/// machines: the real Go, wrapped by counting scripts, and the payloads.
///
/// `<dir>/host/go` is on the host toolchain's `PATH`. It answers the probe
/// with GOROOT `<dir>/goroot`, so the host launcher `exec`s
/// `<dir>/goroot/bin/go`, which answers the probe with the real GOROOT and
/// runs the real Go for everything else. `<dir>/tree-go` is the pinned tree's
/// `go`, `<dir>/launcher` the target-mode toolchain.
struct Machine {
    dir: TempDir,
    real_goroot: String,
    real_goversion: String,
}

impl Machine {
    fn new() -> anyhow::Result<Self> {
        let dir = hcore::fsutil::tempdir().context("machine tempdir")?;
        let out = std::process::Command::new("go")
            .args(["env", "GOROOT", "GOVERSION"])
            .output()
            .context("go env GOROOT GOVERSION")?;
        anyhow::ensure!(out.status.success(), "go env: {out:?}");
        let text = String::from_utf8(out.stdout).context("go env output")?;
        let mut lines = text.lines();
        let real_goroot = lines.next().context("GOROOT")?.trim().to_string();
        let real_goversion = lines.next().context("GOVERSION")?.trim().to_string();
        let m = Self {
            dir,
            real_goroot,
            real_goversion,
        };
        std::fs::write(m.log(), "").context("create the go log")?;
        m.set_goversion(&m.real_goversion.clone())?;

        // The pinned tree's `go`: no answer of its own; GOROOT is the real one
        // whatever the consumer set, since the tree holds no std.
        write_script(
            &m.path("tree-go"),
            &format!(
                "#!/bin/sh\nprintf '{tag} %s\\n' \"$*\" >> {log}\nGOROOT={real}\nexport GOROOT\nexec {real}/bin/go \"$@\"\n",
                tag = Tag::Tree.as_str(),
                log = sh_quote(&m.log()),
                real = sh_quote(&m.real_goroot),
            ),
        )?;

        // The target-mode toolchain: a launcher with no GOVERSION line (it is
        // not checked, D36), padded past `exec` with a comment `sh` never
        // reads.
        let mut launcher = format!(
            "#!/bin/sh\nexec {} \"$@\"\n",
            sh_quote(&m.path("goroot/bin/go"))
        );
        let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
        while launcher.len() < PAYLOAD * 2 {
            launcher.push('#');
            for _ in 0..8 {
                launcher.push_str(&format!("{:016x}", xorshift(&mut rng)));
            }
            launcher.push('\n');
        }
        write_script(&m.path("launcher"), &launcher)?;

        let mut fake = Vec::with_capacity(PAYLOAD);
        while fake.len() < PAYLOAD {
            fake.extend_from_slice(&xorshift(&mut rng).to_le_bytes());
        }
        std::fs::write(m.path("fake.bin"), fake).context("write the fake support file")?;
        Ok(m)
    }

    fn path(&self, rel: &str) -> String {
        self.dir.path().join(rel).to_string_lossy().into_owned()
    }

    fn log(&self) -> String {
        self.path("go.log")
    }

    /// The directory holding the host's `go`.
    fn host_path(&self) -> OsString {
        OsString::from(self.path("host"))
    }

    /// (Re)write the host `go` and the launcher's Go so both report `version`
    /// for GOVERSION: "this machine's Go".
    fn set_goversion(&self, version: &str) -> anyhow::Result<()> {
        let script = |tag: Tag, goroot: &str| {
            format!(
                "#!/bin/sh\nprintf '{tag} %s\\n' \"$*\" >> {log}\n\
                 if [ \"$*\" = {probe} ]; then printf '%s\\n%s\\n' {goroot} {version}; exit 0; fi\n\
                 GOROOT={real}\nexport GOROOT\nexec {real}/bin/go \"$@\"\n",
                tag = tag.as_str(),
                log = sh_quote(&self.log()),
                probe = sh_quote(PROBE_ARGS),
                goroot = sh_quote(goroot),
                version = sh_quote(version),
                real = sh_quote(&self.real_goroot),
            )
        };
        write_script(
            &self.path("host/go"),
            &script(Tag::Host, &self.path("goroot")),
        )?;
        write_script(
            &self.path("goroot/bin/go"),
            &script(Tag::Launcher, &self.real_goroot),
        )
    }

    /// Every logged `go` invocation, as `(tag, args)`.
    fn invocations(&self) -> anyhow::Result<Vec<(String, String)>> {
        let log = std::fs::read_to_string(self.log()).context("read the go log")?;
        Ok(log
            .lines()
            .map(|l| {
                let (tag, args) = l.split_once(' ').unwrap_or((l, ""));
                (tag.to_string(), args.to_string())
            })
            .collect())
    }

    /// How many invocations `tag` logged, of `go env GOROOT GOVERSION` only
    /// when `probe_only`.
    fn count(&self, tag: Tag, probe_only: bool) -> anyhow::Result<usize> {
        Ok(self
            .invocations()?
            .iter()
            .filter(|(t, args)| t == tag.as_str() && (!probe_only || args == PROBE_ARGS))
            .count())
    }

    fn truncate_log(&self) -> anyhow::Result<()> {
        std::fs::write(self.log(), "").context("truncate the go log")
    }
}

fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn write_script(path: &str, body: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = Path::new(path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    // Write a sibling and rename: a script `exec`ed by an earlier run may
    // still be open.
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, body).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename onto {}", path.display()))
}

/// An exec runner that counts `prepare` and puts the machine's host `go` on
/// the target's `PATH`, as an environment providing Go does. Each worker has
/// its own; the `runner.json` naming it is the same on both, so the two share
/// one fingerprint.
struct CountingRunner {
    prepares: Arc<AtomicUsize>,
    path: OsString,
}

#[async_trait::async_trait]
impl ExecRunner for CountingRunner {
    fn name(&self) -> &str {
        "counting"
    }

    async fn prepare(
        &self,
        _ctx: &RunnerCtx<'_>,
        mut rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        self.prepares.fetch_add(1, Ordering::SeqCst);
        let mut path = self.path.clone();
        path.push(":/usr/bin:/bin");
        match rewrite.env.iter_mut().find(|(k, _)| k == "PATH") {
            Some(slot) => slot.1 = path,
            None => rewrite.env.push(("PATH".into(), path)),
        }
        Ok(rewrite)
    }
}

/// Which toolchain a worker builds with (the spec's three modes, host split
/// by whether a runner is set).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// `gotool: "<version>"`, under the runner.
    Pinned,
    /// `gotool: "//tools:go"`, under the runner.
    Target,
    /// `gotool: "host"`, under the runner (D26: cached by its fingerprint).
    HostRunner,
    /// `gotool: "host"`, no runner (never cached, once per request).
    HostLocal,
}

impl Mode {
    fn gotool(self) -> &'static str {
        match self {
            Self::Pinned => HERMETIC_GO,
            Self::Target => TARGET_GO,
            Self::HostRunner | Self::HostLocal => HOST_GO,
        }
    }

    fn runner(self) -> Option<String> {
        (self != Self::HostLocal).then(|| RUNNER.to_string())
    }
}

struct Worker {
    ws: Workspace,
    prepares: Arc<AtomicUsize>,
}

impl Worker {
    fn prepares(&self) -> usize {
        self.prepares.load(Ordering::SeqCst)
    }
}

/// A worker over `remote`, its workspace a fresh copy of `with_dep` with the
/// `host` variant, the runner and the target-mode toolchain declared.
fn worker(m: &Machine, mode: Mode, remote: &RemoteCache) -> anyhow::Result<Worker> {
    let dir = fixture("with_dep")?;
    let root = dir.path().to_path_buf();
    std::fs::write(
        root.join("BUILD"),
        format!(
            r#"provider_state(
    provider = "go",
    variants = {{"host": {{"goos": "{}", "goarch": "{}"}}}},
)
"#,
            hcore::htplatform::os(),
            hcore::htplatform::arch(),
        ),
    )
    .context("write the root BUILD")?;
    std::fs::create_dir_all(root.join("tools")).context("create tools/")?;
    std::fs::write(
        root.join("tools/BUILD"),
        format!(
            r#"
target(
    name = "runner",
    driver = "bash",
    run = """cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "go-toolchain-remote-1", "runner": "counting", "config": {{}}}}
JSON""",
    out = "runner.json",
)

target(
    name = "go",
    driver = "bash",
    run = "cp {launcher} $OUT && chmod +x $OUT",
    out = "go",
)
"#,
            launcher = sh_quote(&m.path("launcher")),
        ),
    )
    .context("write tools/BUILD")?;
    open(m, mode, remote, dir)
}

/// A worker with a fresh engine over `dir`, a workspace [`worker`] laid out:
/// its home, and so its local cache, is the one in `dir`.
fn open(m: &Machine, mode: Mode, remote: &RemoteCache, dir: TempDir) -> anyhow::Result<Worker> {
    let prepares = Arc::new(AtomicUsize::new(0));
    let ws = builder(m, dir, mode)?
        .with_remote_cache(remote.uri())
        .with_exec_runner(Arc::new(CountingRunner {
            prepares: Arc::clone(&prepares),
            path: m.host_path(),
        }))
        .build()
        .context("build the worker")?;
    Ok(Worker { ws, prepares })
}

/// The pinned toolchain, served ahead of the go provider: a `bash` target
/// shaped as the `go.toolchain` driver's output, its `go` a counting script
/// over the real Go and its support files holding [`PAYLOAD`] bytes.
fn pinned_fixture(m: &Machine) -> pluginstatictarget::Target {
    use hcore::htvalue::Value;
    // `go.link` runs the tree's linker itself, not through `go`, so the tree
    // carries the real one; everything else goes through the counted `go`.
    let tool_dir = format!(
        "pkg/tool/{}_{}",
        hcore::htplatform::os(),
        hcore::htplatform::arch()
    );
    let run = format!(
        "mkdir -p go/bin go/{tool_dir} && cp {go} go/bin/go && cp {go} go/bin/gofmt && \
         chmod +x go/bin/go go/bin/gofmt && cp {fake} go/pkg/fake.bin && \
         cp {link} go/{tool_dir}/link && echo go{v} > go/VERSION",
        go = sh_quote(&m.path("tree-go")),
        fake = sh_quote(&m.path("fake.bin")),
        link = sh_quote(&format!("{}/{tool_dir}/link", m.real_goroot)),
        v = HERMETIC_GO,
    );
    pluginstatictarget::Target {
        // The address a consumer names: the version's package, with this
        // host's `os`/`arch` args. Without them the consumers resolve the go
        // provider's own toolchain and download the real SDK, and no `tree`
        // line is ever logged.
        addr: format!(
            "//@heph/go/toolchain/{HERMETIC_GO}:go@arch={},os={}",
            hcore::htplatform::arch(),
            hcore::htplatform::os(),
        ),
        driver: "bash".to_string(),
        run: Some(run),
        out: std::collections::HashMap::from([
            ("go".to_string(), vec!["go/bin/go".to_string()]),
            ("gofmt".to_string(), vec!["go/bin/gofmt".to_string()]),
        ]),
        labels: vec!["go-toolchain".to_string()],
        raw_config: std::collections::HashMap::from([(
            "support_files".to_string(),
            Value::List(vec![
                Value::String("go/pkg/".to_string()),
                Value::String("go/VERSION".to_string()),
            ]),
        )]),
        ..Default::default()
    }
}

/// The go plugin as `common`'s harness stands it up, with the host toolchain
/// finding the machine's `go` instead of heph's `PATH`.
fn builder(m: &Machine, dir: TempDir, mode: Mode) -> anyhow::Result<WorkspaceBuilder> {
    let gotool = mode.gotool().to_string();
    let runner = mode.runner();
    let host_path = m.host_path();
    let go_plugin = move |init: &heph::engine::PluginInit| -> anyhow::Result<PluginParts> {
        let provider = plugingo::Provider::with_config(
            init.root.to_path_buf(),
            plugingo::Config {
                foreign_name_guard: true,
                go_version: gotool,
                govet: common::govet_addr(),
                runner: runner.clone(),
                ..Default::default()
            },
            init.runtime.clone(),
        )
        .context("plugingo provider")?;
        let parts = PluginParts::default()
            .with_functions(provider.functions())
            .with_provider(Box::new(provider));
        let mut swapped = 0;
        let parts = plugingo::managed_drivers(runner.clone())
            .into_iter()
            .map(|d| {
                let host = d
                    .config(hplugin::driver::ConfigRequest {})
                    .is_ok_and(|c| c.name == "host_toolchain");
                if !host {
                    return d;
                }
                swapped += 1;
                Box::new(
                    plugingo::GoHostToolchainDriver::new()
                        .with_default_runner(runner.clone())
                        .with_host_path(host_path.clone()),
                )
            })
            .fold(parts, PluginParts::with_managed_driver);
        anyhow::ensure!(
            swapped == 1,
            "the go plugin exports no host_toolchain driver"
        );
        Ok(parts)
    };

    let mut b = WorkspaceBuilder::from_dir(dir).with_provider(|init| {
        Box::new(pluginbuildfile::Provider::new(
            init.root.to_path_buf(),
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    });
    if mode == Mode::Pinned {
        let target = pinned_fixture(m);
        b = b.with_provider(move |_| {
            Box::new(pluginstatictarget::Provider::new(vec![target]).expect("static provider"))
        });
    }
    Ok(b.with_plugin("go", go_plugin)
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .with_managed_driver(Box::new(pluginexec::Driver::new_exec().with_host_path()))
        .with_managed_driver(Box::new(pluginhttp::Driver)))
}

/// Warm a worker in `mode`: build [`BIN`] and wait for its uploads.
async fn warm(m: &Machine, mode: Mode, remote: &RemoteCache) -> anyhow::Result<Vec<u8>> {
    let w = worker(m, mode, remote)?;
    let built = common::artifact_bytes(&*w.ws.run_drained(BIN).await?);
    assert!(
        !built.is_empty(),
        "{mode:?}: the warm build produced a binary"
    );
    assert!(
        remote.object_count() > 0,
        "{mode:?}: the warm build uploaded"
    );
    let launcher_runs = m.count(Tag::Launcher, false)? + m.count(Tag::Tree, false)?;
    assert!(
        launcher_runs > 0,
        "{mode:?}: the warm build ran no Go through the counted toolchain, so the cold \
         worker's zero would prove nothing: {:?}",
        m.invocations()?
    );
    if mode != Mode::HostLocal {
        assert!(
            w.prepares() > 0,
            "{mode:?}: the warm build ran under the runner"
        );
    }
    // The payload reached the warm worker's cache, so it is what a pull would
    // add on the cold one.
    if matches!(mode, Mode::Pinned | Mode::Target) {
        assert!(
            w.ws.local_cache_bytes() >= PAYLOAD as u64 / 2,
            "{mode:?}: the toolchain payload is not in the warm cache ({} bytes)",
            w.ws.local_cache_bytes()
        );
    }
    Ok(built)
}

/// D25: a cold worker over a warm remote, with no changed source, hits every
/// Go target; pulls no toolchain bytes; runs no probe; prepares no runner; and
/// with `host` and no runner runs exactly one `go env` (I5).
async fn cold_worker_full_remote_hit(mode: Mode) -> anyhow::Result<()> {
    let m = Machine::new()?;
    let remote = RemoteCache::new()?;
    let built = warm(&m, mode, &remote).await?;
    m.truncate_log()?;

    let cold = worker(&m, mode, &remote)?;
    let hit = common::artifact_bytes(&*cold.ws.run_drained(BIN).await?);
    assert_eq!(
        hit, built,
        "{mode:?}: the cold worker serves the warm binary"
    );

    let log = m.invocations()?;
    assert_eq!(
        m.count(Tag::Launcher, false)? + m.count(Tag::Tree, false)?,
        0,
        "{mode:?}: a Go action or a probe ran on the cold worker: {log:?}"
    );
    let host_env = if mode == Mode::HostLocal { 1 } else { 0 };
    assert_eq!(
        m.count(Tag::Host, true)?,
        host_env,
        "{mode:?}: the host toolchain's `go env` runs once per request with no runner, \
         and not at all under one: {log:?}"
    );
    assert_eq!(
        m.count(Tag::Host, false)?,
        host_env,
        "{mode:?}: the host `go` ran for something else: {log:?}"
    );
    assert_eq!(
        cold.prepares(),
        0,
        "{mode:?}: the cold worker prepared the runner"
    );
    let bytes = cold.ws.local_cache_bytes();
    assert!(
        bytes < PAYLOAD as u64 / 2,
        "{mode:?}: the cold worker's local cache holds {bytes} bytes, as if it pulled the \
         toolchain"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_worker_full_remote_hit_fetches_no_toolchain_pinned() -> anyhow::Result<()> {
    require_go!();
    cold_worker_full_remote_hit(Mode::Pinned).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_worker_full_remote_hit_fetches_no_toolchain_target() -> anyhow::Result<()> {
    require_go!();
    cold_worker_full_remote_hit(Mode::Target).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_worker_full_remote_hit_fetches_no_toolchain_host_runner() -> anyhow::Result<()> {
    require_go!();
    cold_worker_full_remote_hit(Mode::HostRunner).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_worker_full_remote_hit_fetches_no_toolchain_host_local() -> anyhow::Result<()> {
    require_go!();
    cold_worker_full_remote_hit(Mode::HostLocal).await
}

/// The source `cold_worker_changed_source_*` and D36 change on the cold
/// worker, so its packages miss.
fn change_source(ws: &Workspace) {
    ws.write_file(
        "lib/lib.go",
        "package lib\n\nimport \"fmt\"\n\nfunc Greet(name string) string {\n\treturn fmt.Sprintf(\"hi, %s\", name)\n}\n",
    );
}

/// D25 still builds: a changed source on the cold worker pulls the toolchain
/// (the target-mode launcher, whose padding makes the pull show) and runs its
/// probe exactly once, however many actions run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_worker_changed_source_pulls_toolchain_on_demand() -> anyhow::Result<()> {
    require_go!();
    let mode = Mode::Target;
    let m = Machine::new()?;
    let remote = RemoteCache::new()?;
    let built = warm(&m, mode, &remote).await?;
    m.truncate_log()?;

    let cold = worker(&m, mode, &remote)?;
    change_source(&cold.ws);
    let rebuilt = common::artifact_bytes(&*cold.ws.run_drained(BIN).await?);
    assert_ne!(rebuilt, built, "the changed source built a new binary");

    let log = m.invocations()?;
    let actions = m.count(Tag::Launcher, false)?;
    assert_eq!(
        m.count(Tag::Launcher, true)?,
        1,
        "the probe runs once for every action on the worker: {log:?}"
    );
    assert!(
        actions > 2,
        "the changed package's actions ran on the cold worker: {log:?}"
    );
    assert!(cold.prepares() > 0, "the actions ran under the runner");
    let bytes = cold.ws.local_cache_bytes();
    assert!(
        bytes >= PAYLOAD as u64 / 2,
        "the cold worker ran Go without pulling the toolchain ({bytes} bytes cached)"
    );
    Ok(())
}

/// D36, X5's cross-machine case: the host launcher, cached remotely under the
/// runner's fingerprint, was made on a machine whose Go reported one
/// GOVERSION. On a machine whose runner has the same fingerprint but whose Go
/// reports another, the probe fails, naming the toolchain, the runner and
/// both versions, and caches nothing: the next request probes again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_launcher_from_another_go_fails_the_probe() -> anyhow::Result<()> {
    require_go!();
    let mode = Mode::HostRunner;
    let m = Machine::new()?;
    let remote = RemoteCache::new()?;
    warm(&m, mode, &remote).await?;

    // The other machine: the same paths, another Go behind them.
    let other = "go1.0.0-another-machine";
    m.set_goversion(other)?;
    m.truncate_log()?;

    let cold = worker(&m, mode, &remote)?;
    change_source(&cold.ws);
    let err = match cold.ws.run_drained(BIN).await {
        Ok(_) => panic!(
            "a launcher recorded under {} built on a machine reporting {other}: {:?}",
            m.real_goversion,
            m.invocations()?
        ),
        Err(e) => format!("{e:#}"),
    };
    for needle in [
        HOST_TOOLCHAIN,
        RUNNER,
        m.real_goversion.as_str(),
        other,
        "fingerprint",
    ] {
        assert!(err.contains(needle), "the error names {needle:?}: {err}");
    }
    assert_eq!(
        m.count(Tag::Host, false)?,
        0,
        "the host toolchain ran on the cold worker instead of coming from the remote: {:?}",
        m.invocations()?
    );
    assert_eq!(m.count(Tag::Launcher, true)?, 1, "{:?}", m.invocations()?);

    // Nothing was cached: the next heph process on this workspace probes, and
    // fails, again. A second request on the same engine would not show it:
    // the go provider memoizes its `_golist` reads for its own lifetime,
    // errors included (`import_closure_cache`), so that request fails on the
    // first one's error without resolving the probe. A fresh engine over the
    // same home and local cache is what "the next request" is here.
    let Workspace { dir, engine } = cold.ws;
    drop(engine);
    let next = open(&m, mode, &remote, dir)?;
    assert!(
        next.ws.run_drained(BIN).await.is_err(),
        "the next process built: {:?}",
        m.invocations()?
    );
    assert_eq!(
        m.count(Tag::Launcher, true)?,
        2,
        "the failed probe was cached: {:?}",
        m.invocations()?
    );
    Ok(())
}
