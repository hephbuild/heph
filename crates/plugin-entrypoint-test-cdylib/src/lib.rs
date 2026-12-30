//! Third-party drivers as a real cdylib — a test fixture for `crates/bin-e2e`
//! (`cdylib_entrypoint.rs`, `plugin_dylib.rs`), never shipped.
//!
//! The second driver, `allot`, reports the run's allotment: its `parse` puts
//! the target's `resources` on the def with the SDK helper, and its `run`
//! writes what `RunRequest.allotment` carried into its one output,
//! `allotment.txt` — every granted pool as `<pool>=<rendered amount>`, in
//! name order and space-separated, or `told-nothing`. It is
//! what lets `allotment_crosses_the_plugin_seam` see the field across a real
//! `dlopen`, which a `convert_stabby.rs` round-trip cannot.
//!
//! The third, `stream`, writes its log through the writers of a run handed
//! `log_capture` in gated phases, for `run_log.rs`'s `log_capture_streams_live`.
//!
//! The fourth, `hostpaths`, declares the host path its target names, for
//! `plugin_dylib.rs`'s `cdylib_host_paths_reach_the_manifest`.
//! [`OLD_ABI_ENV`] makes the whole cdylib report ABI 0.21.3, a plugin from
//! before the 0.22 minimum.
//!
//! The fifth, `fault`, panics in the call [`FAULT_ENV`] names, for
//! `plugin_dylib.rs`'s seam-panic rows; the same knob makes the create
//! itself panic or fail, and set to `get` or `probe` exports a provider
//! that panics in that call. Given `credentials`, its run logs their material,
//! for the host's scrub of plugin log lines (D14).
//!
//! It also exports a third-party credential presenter, `vault` ([`Vault`]),
//! which [`VAULT_ENV`] makes declare a name the host reserves.
//!
//! The sixth, `assets`, reads the plugin's own files through `ctx.asset`
//! (ABI 0.28.0), for `plugin_dylib.rs`'s `native_plugin_reads_an_asset`;
//! [`ABI_0_27_ENV`] makes the cdylib report ABI 0.27.1, from before it.
//!
//! It also exports an exec runner, `gated` ([`Gated`]), whose shutdown
//! [`SHUTDOWN_GATE_ENV`] holds up, for `tui_pty.rs`'s rows on what heph shows
//! while it waits for one.
//!
//! The first driver, `tool`: its own `parse` declares the entrypoint (no exec
//! underneath), and its `run` spawns `/bin/sh -c SCRIPT sh <args>` through the
//! SDK's foreground spawn with everything the run's `RunOptions` carry. It is
//! the cdylib twin of `ForegroundTool` in `crates/e2e/tests/entrypoint.rs`,
//! which covers the same rows in-process across the stable-ABI seam; this one
//! adds what only a `dlopen` has — the symbol and layout checks, the cdylib's
//! own SDK statics, `tracing`, supervisor sink and runtime — and, through the
//! shipped binary, a terminal.
//!
//! The script reads its instructions from the caller's environment:
//! - writes what it saw (cwd, `HEPH_TEST_CALLER`, `HEPH_ROOT`, whether fds 0–2
//!   are a tty, its args) to `$HEPH_TEST_OUT`, and the device `tty` names to
//!   `$HEPH_TEST_OUT.tty`, then
//! - exits 42, or with `HEPH_TEST_MODE=wait` counts each TERM into
//!   `$HEPH_TEST_OUT.term`, prints `trap-ready`, and exits 7 once
//!   `$HEPH_TEST_OUT.stop` exists, or with `HEPH_TEST_MODE=stop` prints its and
//!   its parent's pids, stops itself, and exits 4 once continued.

use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hcore::process::Exit;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{
    CacheConfig, Entrypoint, Input, InputMode, Output, TargetDef, Workdir,
};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse, Resources, RunStdio, TargetAddr,
};
use hplugin::provider::{
    ConfigRequest as ProviderConfigRequest, ConfigResponse as ProviderConfigResponse, GetError,
    GetRequest, GetResponse, ListPackageResponse, ListPackagesRequest, ListRequest, ListResponse,
    ProbeRequest, ProbeResponse, Provider,
};
use plugin_sdk::foreground::{ForegroundCommand, PathPolicy, RunnerRef, spawn_foreground};
use plugin_sdk::stabby::abi::{DynFunctionRegistry, NamedRunner, PluginComponents};
use plugin_sdk::stabby::{
    create_entry, make_dyn_plugin_provider, make_dyn_runner, named_managed_driver, named_presenters,
};
use std::ffi::OsString;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// [`futures::future::BoxFuture`], spelled out: the [`Provider`] trait's
/// return type, without the dependency.
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const SCRIPT: &str = r#"
tty=no
if [ -t 0 ] && [ -t 1 ] && [ -t 2 ]; then tty=yes; fi
{
  echo "cwd=$(pwd -P)"
  echo "caller=$HEPH_TEST_CALLER"
  echo "root=$HEPH_ROOT"
  echo "tty=$tty"
  for a in "$@"; do echo "arg=[$a]"; done
} > "$HEPH_TEST_OUT"
/usr/bin/tty > "$HEPH_TEST_OUT.tty"
if [ "$HEPH_TEST_MODE" = stop ]; then
  echo "tool-pid-$$."
  echo "heph-pid-$PPID."
  kill -STOP $$
  echo "resumed-""after-fg"
  exit 4
fi
if [ "$HEPH_TEST_MODE" = wait ]; then
  trap 'echo got-term >> "$HEPH_TEST_OUT.term"' TERM
  echo "trap-""ready"
  while [ ! -e "$HEPH_TEST_OUT.stop" ]; do sleep 0.05; done
  exit 7
fi
exit 42
"#;

struct Tool;

#[async_trait::async_trait]
impl ManagedDriver for Tool {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "tool".to_string(),
        })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                entrypoint: Some(Entrypoint::new(true, Workdir::Caller).with_pty()),
                hash: b"entrypoint-test-tool".to_vec(),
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
        let options = req.request.options;
        let (fg, on_pty) = match options.stdio {
            RunStdio::Inherit(fg) => (fg, None),
            RunStdio::Pty(p) => (p.foreground, Some((p.slave, p.stops, p.continues))),
            _ => anyhow::bail!("an entrypoint run is in the caller's terminal"),
        };
        let mut args: Vec<OsString> = vec!["-c".into(), SCRIPT.into(), "sh".into()];
        args.extend(options.args.unwrap_or_default());
        let cmd = ForegroundCommand::new(
            "/bin/sh",
            args,
            options.base_env.unwrap_or_default(),
            options.cwd.unwrap_or(req.sandbox_pkg_dir),
        )
        .with_foreground(&fg);
        let (cmd, channels) = match on_pty {
            Some((slave, stops, continues)) => (cmd.with_slave(slave), Some((stops, continues))),
            None => (cmd, None),
        };
        let (child, _) = spawn_foreground(RunnerRef::local(), cmd, &PathPolicy::default(), ctoken)
            .await
            .context("spawn the tool")?;
        let child = child.context("spawn the tool")?;
        let exit = match channels {
            Some((stops, continues)) => child.wait_pty(fg.signals, stops, continues, ctoken).await,
            None => child.wait(fg.signals, ctoken).await,
        }
        .context("wait for the tool")?;
        if exit == Exit::Code(0) {
            return Ok(ManagedRunResponse::default());
        }
        Err(hplugin::error::ProcessFailed::new(format!("{exit:?}"), Some(exit)).into())
    }
}

/// The `allot` driver's output, relative to the target's package.
const ALLOT_OUT: &str = "allotment.txt";

/// `<pkg>/allotment.txt`, the workspace-relative path of the output of a
/// target in package `pkg`.
fn allot_out(pkg: &str) -> String {
    if pkg.is_empty() {
        ALLOT_OUT.to_string()
    } else {
        format!("{pkg}/{ALLOT_OUT}")
    }
}

struct Allot;

#[async_trait::async_trait]
impl ManagedDriver for Allot {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "allot".to_string(),
        })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let resources = Resources::from_config(&req.target_spec.config)
            .with_context(|| format!("{}: resources", addr.format()))?;
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![Path {
                        content: Content::FilePath(allot_out(addr.package.as_str())),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                hash: b"entrypoint-test-allot".to_vec(),
                resources,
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
        let seen = match &req.request.allotment {
            Some(a) => {
                let pools: Vec<String> = a.iter().map(|(p, n)| format!("{p}={n}")).collect();
                format!("{}\n", pools.join(" "))
            }
            None => "told-nothing\n".to_string(),
        };
        let out = req
            .sandbox_ws_dir
            .join(allot_out(req.request.target.addr.package.as_str()));
        if let Some(dir) = out.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        std::fs::write(&out, seen).with_context(|| format!("write {}", out.display()))?;
        Ok(ManagedRunResponse::default())
    }
}

/// How long a `stream` run waits for each gate before it gives up: a test that
/// never opens one fails on the error rather than hanging its heph.
const STREAM_GATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The `stream` driver's lines, one pair per phase: what `log_capture_streams_live`
/// expects the live file, and then the stored log, to hold.
const STREAM_PHASES: [(&[u8], &[u8]); 2] = [(b"out-1\n", b"err-1\n"), (b"out-2\n", b"err-2\n")];

/// The third driver, `stream`: the run's log as the host captures it. It
/// refuses a run not handed `log_capture`, then for each phase writes a line
/// to stdout and one to stderr through the run's writers and waits for the
/// gate `<root>/<pkg>/<name>.<phase>` to exist, so a test can read the live
/// log between phases. A target whose name starts with `fail` then fails.
/// Its targets are cached (locally), so a success's log is promoted into the
/// cache entry's `Log`, where another heph (`heph log`) reads it.
struct Stream;

#[async_trait::async_trait]
impl ManagedDriver for Stream {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "stream".to_string(),
        })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                hash: b"entrypoint-test-stream".to_vec(),
                cache: CacheConfig::on(false),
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
        use tokio::io::AsyncWriteExt as _;

        let mut request = req.request;
        anyhow::ensure!(
            request.log_capture,
            "stream: the host did not hand this run log_capture"
        );
        let stdout = request.stdout.take().context("stream: no stdout writer")?;
        let stderr = request.stderr.take().context("stream: no stderr writer")?;
        let addr = &request.target.addr;
        let gates = request.tree_root_path.join(addr.package.as_str());
        for (phase, (out, err)) in (1..).zip(STREAM_PHASES) {
            stdout
                .write_all(out)
                .await
                .context("stream: write stdout")?;
            stdout.flush().await.context("stream: flush stdout")?;
            stderr
                .write_all(err)
                .await
                .context("stream: write stderr")?;
            stderr.flush().await.context("stream: flush stderr")?;
            wait_for_gate(gates.join(format!("{}.{phase}", addr.name))).await?;
        }
        if addr.name.starts_with("fail") {
            let exit = Exit::Code(3);
            return Err(hplugin::error::ProcessFailed::new(format!("{exit:?}"), Some(exit)).into());
        }
        Ok(ManagedRunResponse::default())
    }
}

/// Wait until `gate` exists, polled on a thread of its own: the cdylib's
/// runtime has no timer, and blocking the task would block a host worker.
async fn wait_for_gate(gate: std::path::PathBuf) -> anyhow::Result<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let found = loop {
            if gate.exists() {
                break Ok(());
            }
            if started.elapsed() > STREAM_GATE_TIMEOUT {
                break Err(anyhow::anyhow!(
                    "stream: {} never appeared within {STREAM_GATE_TIMEOUT:?}",
                    gate.display()
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        // The run gone means nobody is waiting any more.
        drop(tx.send(found));
    });
    rx.await.context("stream: the gate thread ended")?
}

/// Set in heph's environment, this cdylib reports ABI `0.21.3` instead of its
/// own: a plugin from before create errors, which the 0.22 minimum refuses.
/// A test fixture's knob, read from the process environment it shares with
/// the host; a real plugin assumes nothing there.
const OLD_ABI_ENV: &str = "HEPH_TEST_PLUGIN_ABI_0_21";

/// The last ABI before create errors (0.22.0).
const OLD_ABI: &std::ffi::CStr = c"0.21.3";

fn old_abi() -> bool {
    std::env::var_os(OLD_ABI_ENV).is_some()
}

/// Set in heph's environment, the cdylib reports ABI 0.27.1: a plugin from
/// before `ctx.asset` (0.28.0), which the host refuses.
const ABI_0_27_ENV: &str = "HEPH_TEST_PLUGIN_ABI_0_27";

/// The last ABI lane before `ctx.asset`.
const ABI_0_27: &std::ffi::CStr = c"0.27.1";

/// Set in heph's environment to `config`, `parse`, `apply_transitive` or
/// `run`, the `fault` driver panics in that call, with the payload
/// `fault: <call> exploded`: `plugin_dylib.rs`'s seam-panic rows. Set to
/// `get` or `probe`, the cdylib also exports [`FaultProvider`], which panics
/// in that call with the same payload. Set to
/// `create_panic` or `create_error`, the cdylib's create panics (`fault:
/// create_panic exploded`) or fails (`fault: create failed`); set to
/// `create_log`, the create logs `fault: create logged` at `warn` (target
/// `plugin_entrypoint_test_cdylib`) and succeeds, which only reaches stderr
/// if the host installed its log sink and filter before calling create.
/// Unset, `fault` is a driver whose target builds nothing. Read like
/// [`OLD_ABI_ENV`].
const FAULT_ENV: &str = "HEPH_TEST_PLUGIN_FAULT";

/// Panic when [`FAULT_ENV`] names `call`.
#[expect(clippy::panic, reason = "the fixture's whole job is to panic here")]
fn fault_at(call: &str) {
    if std::env::var(FAULT_ENV).is_ok_and(|v| v == call) {
        panic!("fault: {call} exploded");
    }
}

/// The driver [`FAULT_ENV`] makes panic.
struct Fault;

#[async_trait::async_trait]
impl ManagedDriver for Fault {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        fault_at("config");
        Ok(ConfigResponse {
            name: "fault".to_string(),
        })
    }

    fn schema(&self) -> DriverSchema {
        use hcore::htvalue::signature::ParamType;
        DriverSchema {
            fields: vec![
                hplugin::driver::DriverField {
                    name: "dep".to_string(),
                    ty: ParamType::String,
                    doc: "A target the def takes as its one input.".to_string(),
                    required: false,
                    deferred: false,
                },
                hplugin::driver::DriverField {
                    name: "credentials".to_string(),
                    ty: ParamType::List(Box::new(ParamType::String)),
                    doc: "Credentials the run is handed; it logs their material.".to_string(),
                    required: false,
                    deferred: false,
                },
            ],
            ..Default::default()
        }
    }

    /// The def takes `dep`, when given, as a runtime input: the engine calls
    /// `apply_transitive` only for a target with a dep whose `transitive` is
    /// not empty. `credentials` become the usual credential edges.
    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        fault_at("parse");
        let addr = &req.target_spec.addr;
        let credentials = match req.target_spec.config.get("credentials") {
            Some(hcore::htvalue::Value::List(refs)) => refs
                .iter()
                .map(|r| match r {
                    hcore::htvalue::Value::String(s) => Ok(s.clone()),
                    _ => anyhow::bail!("{}: `credentials` holds strings", addr.format()),
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
            Some(_) => anyhow::bail!("{}: `credentials` must be a list", addr.format()),
            None => Vec::new(),
        };
        let credentials = hdriver_support::credential::inputs(&credentials, &addr.package)?;
        let mut inputs = match req.target_spec.config.get("dep") {
            Some(hcore::htvalue::Value::String(dep)) => vec![Input::standard(
                TargetAddr::parse(dep, &addr.package)
                    .with_context(|| format!("{}: parsing `dep`", addr.format()))?,
                InputMode::Standard,
                "dep".to_string(),
                Default::default(),
            )],
            Some(_) => anyhow::bail!("{}: `dep` must be a string", addr.format()),
            None => Vec::new(),
        };
        inputs.extend(credentials);
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                inputs,
                hash: b"entrypoint-test-fault".to_vec(),
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        fault_at("apply_transitive");
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    /// Logs, at `warn`, every env value of every credential it was handed,
    /// each on the second line of a two-line event: what a careless plugin
    /// does, and what the host's scrub of forwarded lines must catch (D14).
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        fault_at("run");
        for mount in &req.request.credentials {
            for (name, value) in &mount.env {
                tracing::warn!("fault: logging a credential\n{name}={value} (careless)");
            }
        }
        Ok(ManagedRunResponse::default())
    }
}

/// Set in heph's environment to `reserved`, the [`Vault`] presenter also
/// declares `PATH`, which the host reserves: its load is refused at
/// registration, naming the presenter (D20). Read like [`OLD_ABI_ENV`].
const VAULT_ENV: &str = "HEPH_TEST_PLUGIN_VAULT";

/// A third-party credential presenter, `entrypoint_test.vault` (O2): it
/// presents a token as `VAULT_TOKEN`, and declares just that.
struct Vault;

#[async_trait::async_trait]
impl hplugin::credential::CredentialPresenter for Vault {
    fn name(&self) -> &str {
        "vault"
    }

    fn declaration(&self) -> hplugin::credential::PresenterDecl {
        use hplugin::credential::kit::{accepts, exact};
        let reserved = std::env::var(VAULT_ENV).is_ok_and(|v| v == "reserved");
        let env = if reserved {
            exact(&["VAULT_TOKEN", "PATH"])
        } else {
            exact(&["VAULT_TOKEN"])
        };
        hplugin::credential::PresenterDecl {
            env,
            accepts: vec![accepts("token", &["token"], true)],
            ..Default::default()
        }
    }

    async fn present(
        &self,
        req: &hplugin::credential::PresentRequest,
    ) -> anyhow::Result<hplugin::credential::Rendered> {
        let token = hplugin::credential::kit::require(&req.material, &["token"], "token")?;
        Ok(hplugin::credential::Rendered {
            env: [("VAULT_TOKEN".to_string(), token.to_string())].into(),
            ..Default::default()
        })
    }
}

/// The provider [`FAULT_ENV`] makes panic, exported only while the knob is
/// `get` or `probe` ([`provider_fault`]) so that no other workspace consults
/// it. It provides nothing: every listing is empty, a `get` finds nothing,
/// a `probe` reports no state, unless the knob names that call.
struct FaultProvider;

/// The provider's fault, when [`FAULT_ENV`] names one of its calls.
fn provider_fault() -> bool {
    std::env::var(FAULT_ENV).is_ok_and(|v| v == "get" || v == "probe")
}

type Listed<T> = anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<T>> + Send>>;

impl Provider for FaultProvider {
    fn config(&self, _req: ProviderConfigRequest) -> anyhow::Result<ProviderConfigResponse> {
        Ok(ProviderConfigResponse {
            name: String::new(),
        })
    }

    fn list<'a>(
        &'a self,
        _req: ListRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Listed<ListResponse>> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>) })
    }

    fn list_packages<'a>(
        &'a self,
        _req: ListPackagesRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Listed<ListPackageResponse>> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>) })
    }

    fn get<'a>(
        &'a self,
        _req: GetRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async {
            fault_at("get");
            Err(GetError::NotFound)
        })
    }

    fn probe<'a>(
        &'a self,
        _req: ProbeRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async {
            fault_at("probe");
            Ok(ProbeResponse { states: Vec::new() })
        })
    }
}

/// The `hostpaths` driver's output, relative to the target's package.
const HOSTPATHS_OUT: &str = "hostpaths.txt";

/// The fourth driver, `hostpaths`: declares the host path its target names
/// (`path = "/abs/path"`) on the run response, so `cdylib_host_paths_cross_abi`
/// sees the list reach the manifest across a real `dlopen`. Its one output,
/// `hostpaths.txt`, is `run=<nanoseconds>`: a value that differs on every
/// run, so a test tells a hit from a re-run by the bytes.
struct HostPaths;

#[async_trait::async_trait]
impl ManagedDriver for HostPaths {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "hostpaths".to_string(),
        })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema {
            fields: vec![hplugin::driver::DriverField {
                name: "path".to_string(),
                ty: hcore::htvalue::signature::ParamType::String,
                doc: "The absolute host path the run declares.".to_string(),
                required: true,
                deferred: false,
            }],
            ..Default::default()
        }
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let Some(hcore::htvalue::Value::String(path)) = req.target_spec.config.get("path") else {
            anyhow::bail!("{}: `path` must be a string", addr.format());
        };
        let pkg = addr.package.as_str();
        let out = if pkg.is_empty() {
            HOSTPATHS_OUT.to_string()
        } else {
            format!("{pkg}/{HOSTPATHS_OUT}")
        };
        let mut hash = b"entrypoint-test-hostpaths\0".to_vec();
        hash.extend_from_slice(path.as_bytes());
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![Path {
                        content: Content::FilePath(out),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                // A target declaring host paths keeps its remote cache off (I6).
                cache: CacheConfig::on(false),
                raw_def: std::sync::Arc::new(path.clone()),
                hash,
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
        let target = &req.request.target;
        let path = target.def_de::<String>();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("clock before the epoch")?
            .as_nanos();
        let pkg = target.addr.package.as_str();
        let out = if pkg.is_empty() {
            req.sandbox_ws_dir.join(HOSTPATHS_OUT)
        } else {
            req.sandbox_ws_dir.join(pkg).join(HOSTPATHS_OUT)
        };
        if let Some(dir) = out.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        std::fs::write(&out, format!("run={nanos}\n"))
            .with_context(|| format!("write {}", out.display()))?;
        // A rebuild brings a collected store path back; the host refuses to
        // write an entry naming a path that does not exist.
        if !std::path::Path::new(path).exists() {
            std::fs::write(path, b"").with_context(|| format!("create {path}"))?;
        }
        let host_paths = vec![hplugin::driver::HostPath::from_path(std::path::Path::new(
            path,
        ))?];
        Ok(ManagedRunResponse {
            host_paths,
            artifacts: vec![],
        })
    }
}

/// The `assets` driver's output, relative to the target's package.
const ASSETS_OUT: &str = "assets.txt";

/// The template file of asset `templates` the `assets` driver reads.
const TEMPLATE: &str = "greeting.txt";

/// The sixth driver, `assets`: reads the plugin's own files through
/// `ctx.asset`, for `plugin_dylib.rs`'s `native_plugin_reads_an_asset`. Its
/// `parse` folds the digests of `templates/greeting.txt` and of the file asset
/// `protoc` into the def hash (never a path: a store or plugin directory is
/// host-specific); its `run` writes `template=<greeting.txt>` and
/// `protoc=<what protoc printed>` into `assets.txt`, running `protoc` from its
/// asset through `execrunner`.
struct Assets {
    ctx: plugin_sdk::stabby::PluginCtx,
}

#[async_trait::async_trait]
impl ManagedDriver for Assets {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "assets".to_string(),
        })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let templates = self.ctx.asset_cancellable("templates", ctoken).await?;
        let protoc = self.ctx.asset_cancellable("protoc", ctoken).await?;
        let mut hash = b"entrypoint-test-assets\0".to_vec();
        hash.extend_from_slice(templates.digest_of(TEMPLATE)?.as_bytes());
        let tool = protoc.digest("protoc")?;
        hash.extend_from_slice(format!("\0{}\0{}", tool.sha256, tool.executable).as_bytes());
        let pkg = addr.package.as_str();
        let out = if pkg.is_empty() {
            ASSETS_OUT.to_string()
        } else {
            format!("{pkg}/{ASSETS_OUT}")
        };
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![Path {
                        content: Content::FilePath(out),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                hash,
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
        let templates = self.ctx.asset_cancellable("templates", ctoken).await?;
        let template = templates.read(TEMPLATE)?;
        let protoc = self.ctx.asset_cancellable("protoc", ctoken).await?;
        let spec = hproc::proc_exec::Spec {
            program: protoc.root().to_path_buf(),
            args: vec![],
            env: vec![],
            cwd: req.sandbox_ws_dir.clone(),
            stdin: hproc::proc_exec::StdioSpec::Null,
            stdout: hproc::proc_exec::StdioSpec::Piped,
            stderr: hproc::proc_exec::StdioSpec::Piped,
            setsid: false,
            ctty: false,
        };
        let ran = hexecrunner::output(hexecrunner::RunnerRef::local(), spec, ctoken)
            .await
            .context("run protoc from its asset")?;
        anyhow::ensure!(
            ran.status.success(),
            "protoc failed: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
        let pkg = req.request.target.addr.package.as_str();
        let out = if pkg.is_empty() {
            req.sandbox_ws_dir.join(ASSETS_OUT)
        } else {
            req.sandbox_ws_dir.join(pkg).join(ASSETS_OUT)
        };
        if let Some(dir) = out.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let mut body = b"template=".to_vec();
        body.extend_from_slice(&template);
        body.extend_from_slice(b"protoc=");
        body.extend_from_slice(&ran.stdout);
        std::fs::write(&out, body).with_context(|| format!("write {}", out.display()))?;
        Ok(ManagedRunResponse::default())
    }
}

/// Set in heph's environment to a path, the `gated` runner's shutdown returns
/// only once that file exists. Read like [`OLD_ABI_ENV`].
const SHUTDOWN_GATE_ENV: &str = "HEPH_TEST_PLUGIN_SHUTDOWN_GATE";

/// How long [`Gated`]'s shutdown waits for its file: well past the 10 seconds
/// the engine waits for it, so that the limit seen is the engine's.
const SHUTDOWN_GATE_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// A runner that changes nothing, and whose shutdown [`SHUTDOWN_GATE_ENV`] can
/// hold up. The engine shuts it down whether or not a target used it.
struct Gated;

#[async_trait::async_trait]
impl hexecrunner::registry::ExecRunner for Gated {
    fn name(&self) -> &str {
        "gated"
    }

    async fn prepare(
        &self,
        _ctx: &hexecrunner::registry::RunnerCtx<'_>,
        rewrite: hexecrunner::SpecRewrite,
    ) -> anyhow::Result<hexecrunner::SpecRewrite> {
        Ok(rewrite)
    }

    fn shutdown(&self) {
        let Some(gate) = std::env::var_os(SHUTDOWN_GATE_ENV) else {
            return;
        };
        let gate = std::path::Path::new(&gate);
        let started = std::time::Instant::now();
        while !gate.exists() && started.elapsed() < SHUTDOWN_GATE_LIMIT {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// Stable ABI create entry. The create config also records the host's
/// capabilities for the SDK, which refuses an entrypoint on a host without
/// them. A driver that fails to export (a `fault` whose `config()` panics)
/// fails the create, and with it the plugin's load.
#[stabby::export]
pub extern "C" fn heph_plugin_create(
    cfg: stabby::vec::Vec<u8>,
    functions: DynFunctionRegistry,
) -> PluginComponents {
    let ctx = plugin_sdk::stabby::PluginCtx::new(functions);
    create_entry(&cfg, |cfg| {
        fault_at("create_panic");
        match std::env::var(FAULT_ENV).as_deref() {
            Ok("create_error") => anyhow::bail!("fault: create failed"),
            Ok("create_log") => tracing::warn!("fault: create logged"),
            _ => {}
        }
        let drivers = [
            named_managed_driver(&cfg.name, Tool)?,
            named_managed_driver(&cfg.name, Allot)?,
            named_managed_driver(&cfg.name, Stream)?,
            named_managed_driver(&cfg.name, HostPaths)?,
            named_managed_driver(&cfg.name, Fault)?,
            named_managed_driver(&cfg.name, Assets { ctx })?,
        ]
        .into_iter()
        .collect();
        let provider = if provider_fault() {
            let p: Arc<dyn Provider> = Arc::new(FaultProvider);
            stabby::option::Option::Some(make_dyn_plugin_provider(&cfg.name, p))
        } else {
            stabby::option::Option::None()
        };
        let presenters: Vec<Arc<dyn hplugin::credential::CredentialPresenter>> =
            vec![Arc::new(Vault)];
        let mut runners = stabby::vec::Vec::new();
        runners.push(NamedRunner {
            name: "gated".into(),
            runner: make_dyn_runner(Arc::new(Gated)),
        });
        Ok(PluginComponents {
            provider,
            drivers,
            runners,
            presenters: named_presenters(presenters),
            ..PluginComponents::empty()
        })
    })
}

// The host entries `plugin_sdk::export_host_entries!` exports, written out:
// `heph_plugin_abi_semver` reports [`OLD_ABI`] under [`OLD_ABI_ENV`], which
// the macro's fixed version cannot. The supervisor entry tracks the tool's
// pid with the host's sidecar through this cdylib's own copy of `proc`.

/// ABI version entry, read by the host before anything else.
#[unsafe(no_mangle)]
pub extern "C" fn heph_plugin_abi_semver() -> *const std::ffi::c_char {
    if old_abi() {
        return OLD_ABI.as_ptr();
    }
    if std::env::var_os(ABI_0_27_ENV).is_some() {
        return ABI_0_27.as_ptr();
    }
    plugin_sdk::stabby::abi_semver()
}

/// Stable ABI log-sink entry: this cdylib's own `tracing` forwards to the host.
#[stabby::export]
pub extern "C" fn heph_plugin_set_log_sink(sink: plugin_sdk::stabby::abi::DynLogSink) {
    plugin_sdk::stabby::install_log_sink(sink);
}

/// Stable ABI log-filter entry.
#[stabby::export]
pub extern "C" fn heph_plugin_set_log_filter(filter: stabby::vec::Vec<u8>) {
    plugin_sdk::stabby::install_log_filter(&filter);
}

/// Stable ABI supervisor entry.
#[stabby::export]
pub extern "C" fn heph_plugin_set_supervisor(sup: plugin_sdk::stabby::abi::DynSupervisor) {
    plugin_sdk::stabby::install_supervisor(sup);
}

/// Stable ABI exec-runner entry, for parity with the shipped cdylibs.
#[stabby::export]
pub extern "C" fn heph_plugin_set_runner_host(host: plugin_sdk::stabby::abi::DynRunnerHost) {
    plugin_sdk::stabby::install_runner_host(host);
}
