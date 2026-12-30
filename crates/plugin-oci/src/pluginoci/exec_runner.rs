//! The `oci` exec runner: hold one container open per environment and run each
//! target in it with `docker exec`.
//!
//! # Why this is a runner and not a `session` config
//!
//! This plugin used to emit `"runner": "session"` with a `docker run` launch,
//! and let the builtin hold that container open. That works, and for devenv it
//! remains the right answer — but it costs two things a container should not
//! have to pay.
//!
//! - **The heph binary had to run inside the image.** `session` works by
//!   launching `heph __runner-agent` *in* the environment, so the container
//!   needed heph's own binary bind-mounted in and executable there. On macOS it
//!   simply is not: the host binary is Darwin and the image is Linux, which is
//!   why `example/execrunner` carries a note saying its container check only
//!   works on Linux. `docker exec` needs nothing of heph inside the image.
//! - **A `session` launch argv is static.** It is fixed when the runner target
//!   is built, so it cannot carry anything per-exec — and a target's cwd is
//!   per-exec by definition. The agent papered over this by being handed the
//!   spec through a socket. Running `docker exec -w <cwd>` says it directly.
//!
//! # Terminal
//!
//! `docker exec` connects the target's stdio through the daemon rather than
//! handing it heph's PTY slave: the docker *client* is what owns the slave. So
//! a target on a terminal (`RunnerCtx::tty`: a `--shell`, or an entrypoint run
//! on the caller's terminal) enters with `-i -t`, and the tool gets a terminal
//! the daemon allocates — typed input reaches it, and a resize reaches the
//! client as `SIGWINCH` (it is in the terminal's foreground process group),
//! which forwards the size to the container's tty. What stays
//! docker's is the line discipline: that terminal is the container's, not
//! heph's slave, so its termios are the daemon's defaults rather than the
//! caller's that the driver copies onto its own PTY. The `session` form could
//! not do better — the agent could pass descriptors, but only to a process the
//! *container's* `docker run` had already started, not to one the daemon
//! attaches later. `docs/EXEC_RUNNERS.md` records what remains.
//!
//! # Paths
//!
//! Every absolute path in the rewritten spec is a host path the driver already
//! computed — `$OUT`, `SRC_*`, tool symlinks. The workspace root and heph's home
//! are therefore bind-mounted **at the same paths inside**, and a remapped mount
//! would leave targets resolving paths that do not exist. That constraint is
//! unchanged from the `session` form and is why the mounts are not configurable.

use super::docker_cli::{DeadlineExceeded, docker_output, docker_output_within, human};
use anyhow::Context as _;
use futures::future::Either;
use hcore::hasync::Cancellable;
use hcore::paths::lexical;
use hexecrunner::SpecRewrite;
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::{ExecRunner, HostRoute, RunnerCtx};
use hplugin::error::CancelledError;
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The name a `runner.json` selects this by.
pub const RUNNER_NAME: &str = "oci";

/// The runner half of this plugin's `runner.json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OciConfig {
    /// The image, **by digest**: the container that runs the build must be the
    /// one the fingerprint describes even if the tag moves mid-build.
    pub image: String,
    /// Host paths bind-mounted at the same path inside, next to those that
    /// heph names for the run ([`mounted`]). See the module note.
    #[serde(default)]
    pub mounts: Vec<String>,
    /// Extra `docker run` arguments from the runner target (`--network`, extra
    /// `-v`, `--user`).
    #[serde(default)]
    pub run_args: Vec<String>,
    /// The `docker` binary, so a target can point at a compatible CLI.
    #[serde(default = "default_docker")]
    pub docker: String,
}

fn default_docker() -> String {
    "docker".to_string()
}

/// Host environment the `docker` **client** needs to reach the daemon.
///
/// Deliberately an allowlist, and deliberately separate from the target's
/// environment: the target's goes inside via `-e`, and this is only what the
/// client process itself reads. Passing everything would put the developer's
/// ambient environment into a spawn whose cache key claims the container's.
///
/// `DOCKER_HOST`/`DOCKER_CONTEXT`/`DOCKER_CONFIG` are how a non-default daemon
/// is found (OrbStack, Colima, a remote socket); `HOME` is where the client
/// reads `~/.docker/config.json`; `PATH` is for the client's own helpers
/// (credential stores, buildx).
const CLIENT_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
    "XDG_RUNTIME_DIR",
];

fn client_env() -> Vec<(OsString, OsString)> {
    CLIENT_ENV
        .iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (OsString::from(k), v)))
        .collect()
}

/// Resolve the `docker` binary to an absolute path.
///
/// The rewritten spec is spawned with a cleared environment, so a bare name has
/// no `PATH` to be found on — and the sandbox `PATH` a driver would supply is
/// the *target's*, which has nothing to do with where this host keeps docker.
/// Resolved here, in the process that actually knows.
fn resolve_docker(bin: &str) -> anyhow::Result<std::path::PathBuf> {
    if bin.contains('/') {
        return Ok(std::path::PathBuf::from(bin));
    }
    let path = std::env::var_os("PATH")
        .ok_or_else(|| anyhow::anyhow!("oci runner: PATH is not set, cannot locate {bin:?}"))?;
    std::env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
        .ok_or_else(|| anyhow::anyhow!("oci runner: {bin:?} not found on this host's PATH"))
}

/// What a container is held for: the runner's address, its fingerprint and
/// [`RunnerCtx::visible_dirs`].
///
/// The first two are what the builtin session pool is keyed on, and for the
/// same reason: a rebuilt image moves the fingerprint, so the next exec gets a
/// new container rather than the stale one. The directories are a container's
/// mounts, and a target can only enter one that has its own.
type Key = (String, String, Vec<PathBuf>);

/// A container held open for one [`Key`].
struct Live {
    id: String,
    docker: String,
    /// The image's own `PATH`, read once from the container's config.
    ///
    /// A target's `PATH` reaches the container as an explicit `-e PATH=…`,
    /// which *replaces* the image's rather than extending it. Without the
    /// image's own value behind it, entering a container would strip `/usr/bin`
    /// from every target that declares a tool.
    path: Option<OsString>,
}

pub struct OciRunner {
    /// Held only for a lookup or an insert, never across a `docker` call:
    /// [`shutdown`](ExecRunner::shutdown) takes it synchronously.
    live: Mutex<HashMap<Key, Live>>,
    /// Held across a container start, so two targets that need the same
    /// environment at once start one container, not two. An async lock: a
    /// waiter that is cancelled just stops waiting, and nothing blocks a
    /// worker thread while the start pulls its image.
    starting: tokio::sync::Mutex<()>,
    /// What each `docker` binary's daemon said of itself, for
    /// [`ExecRunner::route_to_client`]: asked once per binary per process,
    /// and only once it answered (a failure is asked again next time).
    daemons: Mutex<HashMap<String, Daemon>>,
    /// How long `docker info` has to answer: [`DOCKER_INFO_DEADLINE`], and
    /// shorter in tests.
    info_deadline: std::time::Duration,
}

/// What a daemon says of itself in `docker info`, for whether a container
/// on the host network shares this host's loopback.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Daemon {
    /// The daemon's host name (`Name`): this host's when the daemon runs
    /// here, the VM's (`docker-desktop`, `orbstack`, `colima`) when not.
    name: String,
    /// A rootless daemon's host network is its own network namespace.
    rootless: bool,
}

/// Read `docker info --format '{{json .}}'`: `Name`, required, and whether
/// `SecurityOptions` holds `name=rootless`.
fn parse_daemon_info(out: &[u8]) -> Result<Daemon, String> {
    let info: serde_json::Value =
        serde_json::from_slice(out).map_err(|e| format!("`docker info` is not JSON: {e}"))?;
    let name = info
        .get("Name")
        .and_then(serde_json::Value::as_str)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| "`docker info` names no daemon host (`Name`)".to_string())?
        .to_string();
    let rootless = info
        .get("SecurityOptions")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|opts| {
            opts.iter()
                .filter_map(serde_json::Value::as_str)
                .any(|o| o.split(',').any(|kv| kv == "name=rootless"))
        });
    Ok(Daemon { name, rootless })
}

/// This host's name, as a daemon running here reports it (`uname -n`).
fn this_host_name() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// Whether `run_args` give the container the host's network: a `--network`
/// or `--net` whose value is `host`, `=`-joined or as the next argument. The
/// last one given decides, as docker reads a repeated flag. Other flags'
/// values are not modelled, so an argument that only looks like one (the
/// value of a `-e`) is read as one.
fn run_args_share_host_network(run_args: &[String]) -> bool {
    let mut host = false;
    let mut args = run_args.iter();
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            "--network" | "--net" => args.next().map(String::as_str),
            other => other
                .strip_prefix("--network=")
                .or_else(|| other.strip_prefix("--net=")),
        };
        if let Some(value) = value {
            host = value == "host";
        }
    }
    host
}

/// How long `docker info` has to answer before its daemon is taken not to.
/// It is a local query, answered at once by a live daemon; one that has not
/// answered in this long is hung (a stuck Docker Desktop VM, a
/// `DOCKER_HOST=ssh://` to a host that went away).
const DOCKER_INFO_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Why the daemon could not say where it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DaemonError {
    /// `docker info` had not answered when its deadline passed.
    Silent(std::time::Duration),
    /// The run was cancelled while `docker info` was asked.
    Cancelled,
    /// `docker info` failed, or answered something unreadable.
    Failed(String),
}

/// How a target in a container started with `run_args` reaches `endpoint`
/// on this host, named `this_host`; `daemon` asks the daemon about itself,
/// and is awaited only when the answer turns on it (a loopback listener, a
/// host-network container).
///
/// - The helper socket: never. Neither the socket nor heph's binary is
///   mounted into the container.
/// - A loopback listener: only when the container has the host's network
///   and the daemon runs on this host, rootful. A daemon in a VM gives a
///   host-network container the VM's loopback; a rootless one, its own
///   namespace's. A daemon that cannot be asked, or does not answer in
///   time, is taken not to.
async fn route_for(
    endpoint: &ClientEndpoint,
    run_args: &[String],
    this_host: &str,
    daemon: impl std::future::Future<Output = Result<Daemon, DaemonError>>,
) -> ClientRoute {
    match endpoint {
        ClientEndpoint::Loopback(_) => {}
        ClientEndpoint::HelperSocket { .. } => {
            return ClientRoute::unreachable(
                "the container mounts neither the credential helper socket nor heph's binary, \
                 so the command cannot call the helper",
            );
        }
        _ => {
            return ClientRoute::unreachable(
                "the oci runner does not know how a container reaches this endpoint",
            );
        }
    }
    if !run_args_share_host_network(run_args) {
        return ClientRoute::unreachable(
            "the container has a network of its own, whose 127.0.0.1 is not this host's (its \
             `run_args` do not give it `--network=host`)",
        );
    }
    match daemon.await {
        Err(DaemonError::Silent(after)) => ClientRoute::unreachable(format!(
            "the container has the host network, but its daemon did not answer within {} \
             (`docker info`), so where it runs is unknown",
            human(after)
        )),
        // The engine reads a cancelled run's answer as the stop, not as this.
        Err(DaemonError::Cancelled) => ClientRoute::unreachable(
            "the run was cancelled while its daemon was asked where it runs",
        ),
        Err(DaemonError::Failed(e)) => ClientRoute::unreachable(format!(
            "the container has the host network, but its daemon could not say where it runs: {e}"
        )),
        Ok(d) if d.name != this_host => ClientRoute::unreachable(format!(
            "the container has the host network, but its daemon runs on `{}`, not on this host \
             (`{this_host}`): a daemon in a VM gives it the VM's loopback",
            d.name
        )),
        Ok(d) if d.rootless => ClientRoute::unreachable(
            "the container has the host network, but its daemon is rootless: its host network \
             is the daemon's own namespace, not this host's",
        ),
        Ok(_) => ClientRoute::Direct,
    }
}

impl Default for OciRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl OciRunner {
    #[must_use]
    pub fn new() -> Self {
        Self {
            live: Mutex::new(HashMap::new()),
            starting: tokio::sync::Mutex::new(()),
            daemons: Mutex::new(HashMap::new()),
            info_deadline: DOCKER_INFO_DEADLINE,
        }
    }

    /// A runner whose `docker info` has `deadline` to answer.
    #[cfg(test)]
    fn with_info_deadline(deadline: std::time::Duration) -> Self {
        Self {
            info_deadline: deadline,
            ..Self::new()
        }
    }

    fn live(&self, key: &Key) -> anyhow::Result<Option<(String, Option<OsString>)>> {
        let live = self
            .live
            .lock()
            .map_err(|_poisoned| anyhow::anyhow!("oci runner container table poisoned"))?;
        Ok(live.get(key).map(|c| (c.id.clone(), c.path.clone())))
    }

    /// What the daemon `docker` reaches says of itself (`docker info`),
    /// cached per binary once it answered.
    ///
    /// Off the runtime's workers and stopped by `ctoken` (see
    /// [`docker_output`]), and given [`Self::info_deadline`] to answer: a hung
    /// daemon is no answer, not a hung run.
    async fn daemon(
        &self,
        docker: &str,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> Result<Daemon, DaemonError> {
        if let Ok(known) = self.daemons.lock()
            && let Some(d) = known.get(docker)
        {
            return Ok(d.clone());
        }
        let out = docker_output_within(
            docker,
            ["info", "--format", "{{json .}}"],
            ctoken,
            Some(self.info_deadline),
        )
        .await
        .map_err(|e| {
            if let Some(DeadlineExceeded(after)) = e.downcast_ref::<DeadlineExceeded>() {
                DaemonError::Silent(*after)
            } else if hplugin::error::is_cancelled(&e) {
                DaemonError::Cancelled
            } else {
                DaemonError::Failed(format!("run `{docker} info`: {e:#}"))
            }
        })?;
        if !out.status.success() {
            return Err(DaemonError::Failed(format!(
                "`{docker} info` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let d = parse_daemon_info(&out.stdout).map_err(DaemonError::Failed)?;
        if let Ok(mut known) = self.daemons.lock() {
            known.insert(docker.to_string(), d.clone());
        }
        Ok(d)
    }

    /// The container for this environment, starting one if needed.
    ///
    /// Started detached with a command that does nothing and never exits: the
    /// container is a *place to exec into*, so its own entrypoint is irrelevant
    /// and must not be whatever the image happens to declare — an image whose
    /// entrypoint exits immediately would otherwise leave nothing to exec into.
    ///
    /// Every `docker` call here stops on the run's cancellation (see
    /// [`docker_output`]). A cancel that lands after `docker run` started the
    /// container removes it again, so a stopped start leaves nothing running
    /// that `shutdown` does not know about.
    async fn container(
        &self,
        ctx: &RunnerCtx<'_>,
        cfg: &OciConfig,
    ) -> anyhow::Result<(String, Option<OsString>)> {
        let key = (
            ctx.addr.to_string(),
            ctx.fingerprint.to_string(),
            ctx.visible_dirs.to_vec(),
        );
        if let Some(hit) = self.live(&key)? {
            return Ok(hit);
        }
        let _starting = match futures::future::select(
            std::pin::pin!(self.starting.lock()),
            ctx.ctoken.cancelled(),
        )
        .await
        {
            Either::Left((guard, _)) => guard,
            Either::Right(((), _)) => {
                return Err(anyhow::Error::new(CancelledError).context(format!(
                    "oci runner {}: waiting for another target to start its container",
                    ctx.addr
                )));
            }
        };
        // Another target may have started it while this one waited.
        if let Some(hit) = self.live(&key)? {
            return Ok(hit);
        }

        let mut args: Vec<OsString> = vec!["run".into(), "-d".into(), "--rm".into()];
        for dir in mounted(ctx.visible_dirs, &cfg.mounts) {
            args.push("-v".into());
            let mut volume = dir.to_owned();
            volume.push(":");
            volume.push(dir);
            args.push(volume);
        }
        args.extend(cfg.run_args.iter().map(OsString::from));
        args.push(cfg.image.clone().into());
        // `sh -c 'while :; do sleep 3600; done'` rather than `sleep infinity`:
        // busybox and coreutils disagree about `infinity`, and a `FROM scratch`
        // image has neither — but an image with no shell cannot host a build
        // anyway, so a shell is the floor this runner already requires.
        args.push("sh".into());
        args.push("-c".into());
        args.push("while :; do sleep 3600; done".into());

        // A cancel that kills the client mid-start can leave a container the
        // daemon created but never printed: nothing here has its id to remove.
        // The window is the daemon's create-and-start, not the image pull.
        let out = docker_output(&cfg.docker, &args, ctx.ctoken)
            .await
            .with_context(|| format!("oci runner {}: `{} run`", ctx.addr, cfg.docker))?;
        if !out.status.success() {
            anyhow::bail!(
                "oci runner {}: `{} run` failed for image {}: {}",
                ctx.addr,
                cfg.docker,
                cfg.image,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if id.is_empty() {
            anyhow::bail!(
                "oci runner {}: `{} run -d` printed no container id",
                ctx.addr,
                cfg.docker
            );
        }
        // Up and not yet recorded: a cancel from here on removes it.
        let started = Unrecorded {
            docker: &cfg.docker,
            id: Some(&id),
        };
        let path = image_path(&cfg.docker, &id, ctx.ctoken)
            .await
            .with_context(|| format!("oci runner {}: inspect container {id}", ctx.addr))?;
        self.live
            .lock()
            .map_err(|_poisoned| anyhow::anyhow!("oci runner container table poisoned"))?
            .insert(
                key,
                Live {
                    id: id.clone(),
                    docker: cfg.docker.clone(),
                    path: path.clone(),
                },
            );
        started.recorded();
        Ok((id, path))
    }
}

/// The host directories that a container has at the same paths inside: those
/// that heph names for this run, then the `mounts` of the `runner.json` that
/// are none of them. With no `visible_dirs` that is the `mounts` as
/// they are.
///
/// The `mounts` hold the same directories, of the workspace that built the
/// `runner.json`, and may spell one differently (`/ws/`, `/x/../ws`): only one
/// of the two may be mounted there.
fn mounted<'a>(
    visible_dirs: &'a [PathBuf],
    mounts: &'a [String],
) -> impl Iterator<Item = &'a OsStr> {
    let others = mounts
        .iter()
        .filter(|m| !visible_dirs.contains(&lexical(Path::new(m))));
    visible_dirs
        .iter()
        .map(|dir| dir.as_os_str())
        .chain(others.map(OsStr::new))
}

/// A container `docker run` started that the live table does not hold yet.
///
/// Dropped before [`recorded`](Self::recorded) — the start was cancelled or its
/// future dropped — it removes the container, which `shutdown` could not reach.
/// The removal runs on a thread of its own: a drop must not wait on a daemon,
/// and it is best-effort the way `shutdown`'s is.
struct Unrecorded<'a> {
    docker: &'a str,
    id: Option<&'a str>,
}

impl Unrecorded<'_> {
    fn recorded(mut self) {
        self.id = None;
    }
}

impl Drop for Unrecorded<'_> {
    fn drop(&mut self) {
        let Some(id) = self.id else {
            return;
        };
        let (docker, id) = (self.docker.to_string(), id.to_string());
        let removal = std::thread::Builder::new()
            .name("oci-docker-rm".into())
            .spawn(move || remove(&docker, &id));
        if let Err(e) = removal {
            tracing::warn!(error = %e, "could not remove a container whose start was cancelled");
        }
    }
}

/// `docker rm -f`, best-effort: teardown has nowhere to report a failure to.
/// Synchronous on purpose, for `shutdown` (which runs from a `Drop`) and for
/// [`Unrecorded`]'s own thread.
fn remove(docker: &str, id: &str) {
    let mut cmd = std::process::Command::new(docker);
    cmd.args(["rm", "-f", id]);
    hproc::descriptors::pass_only_stdio(&mut cmd);
    drop(cmd.output());
}

/// The `docker exec` argv for one target.
///
/// Separate from [`OciRunner::prepare`] so the argv can be asserted without a
/// daemon: everything above it needs a running container, and this is the part
/// that decides what the target actually sees.
fn exec_args(
    id: &str,
    image_path: Option<&OsStr>,
    tty: bool,
    rewrite: SpecRewrite,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["exec".into()];
    if tty {
        // The target would have owned heph's PTY slave; here the docker client
        // owns it, and only the daemon can give the tool a terminal. `-t` has
        // it allocate one, `-i` attaches stdin to it. A resize sends SIGWINCH
        // to the terminal's foreground process group, which the client is in
        // (it leads the group on heph's PTY, and shares heph's on an inherited
        // terminal), and it forwards the new size to the container's tty: that
        // is how the tool inside follows a live resize.
        // A captured run gets neither — a tool that sees a terminal changes its
        // output (colour, progress bars, `\r\n`), and nothing is there to read
        // it.
        args.push("-i".into());
        args.push("-t".into());
    }
    args.push("-w".into());
    args.push(rewrite.cwd.into_os_string());
    for (k, v) in &rewrite.env {
        args.push("-e".into());
        // `-e KEY=VALUE` as one argument, so a value containing `=` or
        // whitespace survives — docker splits on the first `=` only.
        let mut kv = k.clone();
        kv.push("=");
        if k == "PATH" {
            // `-e PATH` replaces the image's rather than extending it, so the
            // image's own value has to be restored *behind* what the target
            // carries: its declared tools and heph's builtins lead, the image's
            // directories follow. Without this, entering a container would
            // strip `/usr/bin` from every target that declares a tool.
            kv.push(join_path_values(v, image_path));
        } else {
            kv.push(v);
        }
        args.push(kv);
    }
    args.push(OsString::from(id));
    args.push(rewrite.program.into_os_string());
    args.extend(rewrite.args);
    args
}

/// `carried`, then whatever of `image` is not already in it.
///
/// Deduplicated because the two genuinely overlap — a target whose tools live
/// under a mounted host path and an image that ships the same directory — and a
/// `PATH` that grows a duplicate per exec is a real cost on every `execvp` the
/// target makes.
fn join_path_values(carried: &OsStr, image: Option<&OsStr>) -> OsString {
    let Some(image) = image else {
        return carried.to_os_string();
    };
    let mut seen: Vec<PathBuf> = std::env::split_paths(carried).collect();
    let mut out = carried.to_os_string();
    for entry in std::env::split_paths(image) {
        if entry.as_os_str().is_empty() || seen.contains(&entry) {
            continue;
        }
        if !out.is_empty() {
            out.push(":");
        }
        out.push(&entry);
        seen.push(entry);
    }
    out
}

/// The image's `PATH`, read from the running container's config.
///
/// Asked of the daemon rather than of the image, because `docker run` arguments
/// (`--env`) can override it. Best-effort: an unreadable value costs the image's
/// own directories on the target's `PATH`, which is a degraded environment but
/// not a wrong one, and failing the build over it would be worse.
///
/// The one `Err` is a cancellation: a stopped run is not a degraded one.
async fn image_path(
    docker: &str,
    id: &str,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<Option<OsString>> {
    let inspected = docker_output(
        docker,
        [
            "inspect",
            "--format",
            "{{range .Config.Env}}{{println .}}{{end}}",
            id,
        ],
        ctoken,
    )
    .await;
    let out = match inspected {
        Ok(out) if out.status.success() => out,
        Err(e) if e.is::<CancelledError>() => return Err(e),
        Ok(_) | Err(_) => {
            tracing::debug!(
                container = id,
                "could not inspect the container for its PATH; the image's own \
                 directories will not be on the target's PATH"
            );
            return Ok(None);
        }
    };
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("PATH="))
        .filter(|v| !v.is_empty())
        .map(OsString::from))
}

#[async_trait::async_trait]
impl ExecRunner for OciRunner {
    fn name(&self) -> &str {
        RUNNER_NAME
    }

    /// The container's environment is not visible from this process, so the
    /// driver's fallback `PATH` must not be reinstated over it.
    fn supplies_environment(&self) -> bool {
        true
    }

    /// The workspace and heph's home, which holds every sandbox, are
    /// bind-mounted as directories at the same paths (see "Paths" above): a
    /// rename over a presented file inside them reaches the container.
    fn pins_presented_files(&self) -> bool {
        false
    }

    fn host_route(&self) -> Option<&dyn HostRoute> {
        Some(self)
    }

    async fn prepare(
        &self,
        ctx: &RunnerCtx<'_>,
        rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        let cfg = OciConfig::deserialize(ctx.config)
            .map_err(|e| anyhow::anyhow!("oci runner {}: parse config: {e}", ctx.addr))?;
        let (id, image_path) = self.container(ctx, &cfg).await?;

        // `docker exec` rather than a fresh `docker run`: the cwd and the
        // environment are per-exec, and a container that is already up costs
        // nothing to enter.
        let args = exec_args(&id, image_path.as_deref(), ctx.tty, rewrite);
        tracing::debug!(
            runner = ctx.addr,
            container = %id,
            tty = ctx.tty,
            "entering the container with `docker exec`"
        );

        Ok(SpecRewrite {
            program: resolve_docker(&cfg.docker)?,
            args,
            // The client's own environment, not the target's — the target's is
            // already inside the `-e` arguments above. Leaving the target's here
            // would set its variables on the docker client, where they do
            // nothing, and drop the ones the client needs to find the daemon.
            env: client_env(),
            // The client runs here; only the target's cwd is inside.
            cwd: std::env::current_dir().unwrap_or_else(|_e| std::path::PathBuf::from("/")),
        })
    }

    fn shutdown(&self) {
        let Ok(mut live) = self.live.lock() else {
            return;
        };
        for (_key, c) in live.drain() {
            remove(&c.docker, &c.id);
        }
    }
}

#[async_trait::async_trait]
impl HostRoute for OciRunner {
    /// A loopback listener only when the container shares this host's
    /// network: its `run_args` give it the host's (`--network=host`) and its
    /// daemon runs on this host, not in a VM (Docker Desktop, OrbStack,
    /// Colima), whose host network is the VM's. Never the helper socket:
    /// neither it nor heph's binary is mounted into the container. The
    /// daemon is asked only for a host-network config, once per `docker`
    /// binary, under the run's cancellation and a deadline (see
    /// [`route_for`], [`DOCKER_INFO_DEADLINE`]).
    async fn route_to_client(&self, ctx: &RunnerCtx<'_>, endpoint: &ClientEndpoint) -> ClientRoute {
        let cfg = match OciConfig::deserialize(ctx.config) {
            Ok(cfg) => cfg,
            Err(e) => {
                return ClientRoute::unreachable(format!(
                    "its oci runner config could not be read: {e}"
                ));
            }
        };
        let this_host = this_host_name();
        route_for(
            endpoint,
            &cfg.run_args,
            &this_host,
            self.daemon(&cfg.docker, ctx.ctoken),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn ctx_config(json: serde_json::Value) -> OciConfig {
        serde_json::from_value(json).expect("parse")
    }

    /// The reading of `run_args` behind a host-network container, against
    /// the near misses.
    #[test]
    fn run_args_share_the_host_network_only_when_they_say_host() {
        let cases: &[(&[&str], bool)] = &[
            (&[], false),
            (&["--network=host"], true),
            (&["--network", "host"], true),
            (&["--net=host"], true),
            (&["--net", "host"], true),
            (&["--user", "1000", "--network=host", "-v", "/a:/a"], true),
            // Not `host`: a network of the container's own.
            (&["--network=bridge"], false),
            (&["--network=none"], false),
            (&["--network=container:db"], false),
            (&["--network=hostnet"], false),
            (&["--network=HOST"], false),
            (&["--network="], false),
            (&["--networks=host"], false),
            (&["--network-alias=host"], false),
            (&["-v", "host"], false),
            // A dangling flag says nothing.
            (&["--network"], false),
            // The last one decides.
            (&["--network=host", "--network=bridge"], false),
            (&["--network=bridge", "--net", "host"], true),
        ];
        for (args, want) in cases {
            let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
            assert_eq!(run_args_share_host_network(&args), *want, "{args:?}");
        }
    }

    /// `docker info`'s answer, read: the daemon's name, and rootless only
    /// from a `name=rootless` security option; anything else refused.
    #[test]
    fn the_daemon_info_is_read_strictly() {
        let ok = |json: &str| parse_daemon_info(json.as_bytes());
        assert_eq!(
            ok(r#"{"Name":"box","SecurityOptions":["name=seccomp,profile=builtin"]}"#),
            Ok(Daemon {
                name: "box".into(),
                rootless: false
            })
        );
        assert_eq!(
            ok(
                r#"{"Name":"box","SecurityOptions":["name=seccomp,profile=builtin","name=rootless","name=cgroupns"]}"#
            ),
            Ok(Daemon {
                name: "box".into(),
                rootless: true
            })
        );
        assert_eq!(
            ok(r#"{"Name":"box"}"#).map(|d| d.rootless),
            Ok(false),
            "no options: rootful"
        );
        for bad in [
            "",
            "not json",
            "{}",
            r#"{"Name":""}"#,
            r#"{"Name":7}"#,
            r#"{"Name":"box","SecurityOptions":["name=rootlessness"]}"#,
        ] {
            let got = ok(bad);
            if bad.contains("rootlessness") {
                assert_eq!(got.map(|d| d.rootless), Ok(false), "a near miss: {bad}");
            } else {
                assert!(got.is_err(), "{bad:?} is refused: {got:?}");
            }
        }
    }

    /// The decision, over `run_args` and what the daemon says: a loopback
    /// listener is reached directly only by a host-network container on a
    /// rootful daemon on this host; the helper socket never is; and the
    /// daemon is asked only when the answer turns on it.
    #[test]
    fn a_container_reaches_this_host_only_on_its_own_hosts_network() {
        let listener = ClientEndpoint::Loopback(std::net::SocketAddr::from(([127, 0, 0, 1], 9)));
        let socket = ClientEndpoint::HelperSocket {
            path: PathBuf::from("/run/heph/c.sock"),
            command: PathBuf::from("/usr/bin/heph"),
        };
        let host = vec!["--network=host".to_string()];
        let bridge: Vec<String> = vec![];
        let here = || {
            Ok(Daemon {
                name: "box".into(),
                rootless: false,
            })
        };
        let unreachable = |route: ClientRoute, says: &str| match route {
            ClientRoute::Unreachable { reason } => {
                assert!(reason.contains(says), "{says:?} in {reason}");
            }
            other => panic!("unreachable, saying {says:?}: {other:?}"),
        };
        let never = || -> Result<Daemon, DaemonError> { panic!("the daemon is not asked") };
        fn route(
            endpoint: &ClientEndpoint,
            run_args: &[String],
            daemon: impl FnOnce() -> Result<Daemon, DaemonError>,
        ) -> ClientRoute {
            futures::executor::block_on(route_for(
                endpoint,
                run_args,
                "box",
                async move { daemon() },
            ))
        }

        assert_eq!(route(&listener, &host, here), ClientRoute::Direct);
        unreachable(route(&listener, &bridge, never), "a network of its own");
        unreachable(route(&socket, &host, never), "helper socket");
        unreachable(
            route(&listener, &host, || {
                Ok(Daemon {
                    name: "docker-desktop".into(),
                    rootless: false,
                })
            }),
            "runs on `docker-desktop`",
        );
        unreachable(
            route(&listener, &host, || {
                Ok(Daemon {
                    name: "box".into(),
                    rootless: true,
                })
            }),
            "rootless",
        );
        unreachable(
            route(&listener, &host, || {
                Err(DaemonError::Failed("no daemon".into()))
            }),
            "no daemon",
        );
        unreachable(
            route(&listener, &host, || {
                Err(DaemonError::Silent(std::time::Duration::from_secs(10)))
            }),
            "daemon did not answer within 10s",
        );
    }

    /// The end of the whole chain: what the target inside the container is
    /// actually handed. Its declared tools and heph's builtins lead, and the
    /// image's own directories are still there behind them.
    #[test]
    fn the_exec_argv_carries_the_targets_path_ahead_of_the_images() {
        let args = exec_args(
            "deadbeef",
            Some(OsStr::new("/usr/bin:/bin")),
            false,
            SpecRewrite {
                program: PathBuf::from("bash"),
                args: vec![OsString::from("-c"), OsString::from("make")],
                env: vec![(
                    OsString::from("PATH"),
                    OsString::from("/sandbox/bin:/heph/coreutils/bin"),
                )],
                cwd: PathBuf::from("/ws/pkg"),
            },
        );
        let path = args
            .iter()
            .find_map(|a| a.to_str()?.strip_prefix("PATH="))
            .expect("the target's PATH must reach the container");
        assert_eq!(path, "/sandbox/bin:/heph/coreutils/bin:/usr/bin:/bin");
        // The container id must still separate the docker flags from the
        // target's own command.
        let id_at = args.iter().position(|a| a == "deadbeef").expect("id");
        assert_eq!(args[id_at + 1], OsString::from("bash"));
    }

    fn shell_rewrite() -> SpecRewrite {
        SpecRewrite {
            program: PathBuf::from("bash"),
            // The tool's own `-i`: it must stay the tool's, after the id.
            args: vec![OsString::from("-i")],
            env: vec![],
            cwd: PathBuf::from("/ws/pkg"),
        }
    }

    /// The docker flags, i.e. everything before the container id.
    fn docker_flags(args: &[OsString]) -> &[OsString] {
        let id_at = args.iter().position(|a| a == "deadbeef").expect("id");
        &args[..id_at]
    }

    /// A `--shell` has the tool own a terminal, and the docker client owns
    /// heph's PTY slave, so the terminal comes from the daemon: `-t` allocates
    /// one and `-i` attaches stdin to it, both as docker flags ahead of the
    /// container id, with the tool's own argv untouched behind it.
    #[test]
    fn a_shell_enters_the_container_with_a_terminal() {
        let args = exec_args("deadbeef", None, true, shell_rewrite());
        let flags = docker_flags(&args);
        assert!(flags.contains(&OsString::from("-t")), "no -t in {args:?}");
        assert!(flags.contains(&OsString::from("-i")), "no -i in {args:?}");
        let id_at = flags.len();
        assert_eq!(args[id_at + 1], OsString::from("bash"));
        assert_eq!(args[id_at + 2], OsString::from("-i"));
    }

    /// A captured run gets no terminal: a tool that sees one changes its output
    /// (colour, progress bars, `\r\n`) and nothing is there to read it.
    #[test]
    fn a_captured_run_enters_without_a_terminal() {
        let args = exec_args("deadbeef", None, false, shell_rewrite());
        let flags = docker_flags(&args);
        assert!(!flags.contains(&OsString::from("-t")), "-t in {args:?}");
        assert!(!flags.contains(&OsString::from("-i")), "-i in {args:?}");
    }

    /// `-e PATH` replaces the image's, so the image's own directories have to be
    /// restored behind what the target carries — otherwise entering a container
    /// strips `/usr/bin` from every target that declares a tool.
    #[test]
    fn the_image_path_follows_what_the_target_carries() {
        let joined = join_path_values(
            OsStr::new("/sandbox/bin:/heph/coreutils/bin"),
            Some(OsStr::new("/usr/local/bin:/usr/bin:/bin")),
        );
        assert_eq!(
            joined,
            OsString::from("/sandbox/bin:/heph/coreutils/bin:/usr/local/bin:/usr/bin:/bin")
        );
    }

    /// The two overlap in practice — the workspace is mounted at the same path
    /// inside, so a tool directory can appear in both — and a duplicate costs a
    /// wasted `stat` on every `execvp` the target makes.
    #[test]
    fn a_directory_in_both_is_not_repeated() {
        let joined = join_path_values(
            OsStr::new("/sandbox/bin:/usr/bin"),
            Some(OsStr::new("/usr/bin:/bin")),
        );
        assert_eq!(joined, OsString::from("/sandbox/bin:/usr/bin:/bin"));
    }

    /// An image whose `PATH` could not be read leaves the target with exactly
    /// what it carried, rather than failing the build.
    #[test]
    fn an_unreadable_image_path_leaves_the_carried_one_alone() {
        let joined = join_path_values(OsStr::new("/sandbox/bin"), None);
        assert_eq!(joined, OsString::from("/sandbox/bin"));
    }

    #[test]
    fn a_config_needs_only_an_image() {
        let cfg = ctx_config(serde_json::json!({"image": "x@sha256:abc"}));
        assert_eq!(cfg.image, "x@sha256:abc");
        assert_eq!(cfg.docker, "docker");
        assert!(cfg.mounts.is_empty());
    }

    /// A typo in a runner config must fail at parse, not silently do nothing —
    /// the same reason every other config in this tree denies unknown fields.
    #[test]
    fn an_unknown_field_is_refused() {
        let err = serde_json::from_value::<OciConfig>(
            serde_json::json!({"image": "x", "runargs": ["--net"]}),
        )
        .expect_err("must reject");
        assert!(format!("{err}").contains("runargs"), "{err}");
    }

    /// How a test reaches its runner. The plugin has to be kept with it.
    type Way = fn(Arc<OciRunner>) -> (Arc<dyn ExecRunner>, Option<plugin_testkit::Loaded>);

    /// Each of these tests twice: with the runner as it is, and as heph has it
    /// over the plugin interface.
    macro_rules! each_way {
        ($($test:ident)*) => {
            mod direct {
                $(#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $test() {
                    super::$test(|runner| (runner, None)).await;
                })*
            }
            mod linked {
                $(#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $test() {
                    super::$test(|runner| {
                        let plugin = plugin_testkit::Plugin::new().runner(runner);
                        let mut plugin = crate::linked_tests::linked(plugin);
                        (plugin.runners.remove(0), Some(plugin))
                    })
                    .await;
                })*
            }
        };
    }

    each_way! {
        a_container_is_started_once_and_entered_with_the_images_path
        reads_mounts
        pool_key_has_visible_dirs
        visible_dir_wins
        a_hung_docker_call_stops_on_cancellation
        a_start_cancelled_once_the_container_is_up_removes_it
        a_hung_docker_call_dies_with_its_dropped_future
        a_silent_daemon_is_no_route_once_the_deadline_passes
        a_cancel_stops_the_daemon_question
    }

    /// A fake `docker` client: a script that logs each call's arguments to
    /// `calls` and answers by subcommand. `hang` is the shell pattern of the
    /// subcommands that never answer, as a stuck Docker Desktop VM or a
    /// `DOCKER_HOST=ssh://` to a dead host does: such a call records its pid
    /// and then *becomes* the sleep, so the pid it records is the process a
    /// kill must reach. Containers are `cid1`, `cid2`… in the order of their
    /// starts.
    struct FakeDocker {
        dir: tempfile::TempDir,
    }

    impl FakeDocker {
        fn new(hang: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().expect("tempdir");
            let script = dir.path().join("docker");
            let (calls, pid) = (dir.path().join("calls"), dir.path().join("pid"));
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n\
                     echo \"$*\" >> '{calls}'\n\
                     case \"$1\" in\n\
                     {hang}) echo $$ > '{pid}.tmp'; mv '{pid}.tmp' '{pid}'; exec sleep 60 ;;\n\
                     run) echo cid$(grep -c '^run ' '{calls}') ;;\n\
                     inspect) echo HOME=/root; echo PATH=/image/bin ;;\n\
                     esac\n",
                    calls = calls.display(),
                    pid = pid.display(),
                ),
            )
            .expect("write the fake docker");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("make the fake docker executable");
            Self { dir }
        }

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn config(&self) -> serde_json::Value {
            serde_json::json!({
                "image": "x@sha256:abc",
                "docker": self.dir.path().join("docker"),
            })
        }

        /// The fake's pid, if it got as far as recording it.
        fn recorded_pid(&self) -> Option<String> {
            let pid = std::fs::read_to_string(self.dir.path().join("pid")).ok()?;
            Some(pid.trim().to_string())
        }

        /// The fake's pid, once it is running.
        async fn pid(&self) -> String {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if let Some(pid) = self.recorded_pid() {
                        return pid;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the fake docker never started")
        }
    }

    /// Whether `pid` names a process, a zombie included: a child that was
    /// killed but never reaped still answers `kill -0`.
    fn alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    async fn gone(pid: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while alive(pid) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_elapsed| panic!("docker client {pid} outlived its call"));
    }

    fn rewrite() -> SpecRewrite {
        SpecRewrite {
            program: "/bin/true".into(),
            args: Vec::new(),
            env: vec![("PATH".into(), "/sandbox/bin".into())],
            cwd: "/".into(),
        }
    }

    /// `prepare` on a task of its own, under `ctoken`, where heph names no
    /// directory.
    fn spawn_prepare(
        runner: &std::sync::Arc<dyn ExecRunner>,
        config: serde_json::Value,
        ctoken: &std::sync::Arc<hcore::hasync::StdCancellationToken>,
    ) -> tokio::task::JoinHandle<anyhow::Result<SpecRewrite>> {
        spawn_prepare_seeing(&[], runner, config, ctoken)
    }

    /// [`spawn_prepare`] of a target that has to see `dirs`.
    fn spawn_prepare_seeing(
        dirs: &[&str],
        runner: &std::sync::Arc<dyn ExecRunner>,
        config: serde_json::Value,
        ctoken: &std::sync::Arc<hcore::hasync::StdCancellationToken>,
    ) -> tokio::task::JoinHandle<anyhow::Result<SpecRewrite>> {
        let (runner, ctoken) = (runner.clone(), ctoken.clone());
        let dirs: Vec<PathBuf> = dirs.iter().map(PathBuf::from).collect();
        tokio::spawn(async move {
            let ctx = RunnerCtx {
                addr: "//tools:oci",
                fingerprint: "f",
                config: &config,
                visible_dirs: &dirs,
                request_id: None,
                ctoken: ctoken.as_ref(),
                tty: false,
            };
            runner.prepare(&ctx, rewrite()).await
        })
    }

    /// Cancel `ctoken` once the hung call is running, and return its pid with
    /// what `prepare` answered.
    async fn cancel_the_hung_call(
        docker: &FakeDocker,
        run: tokio::task::JoinHandle<anyhow::Result<SpecRewrite>>,
        ctoken: &hcore::hasync::StdCancellationToken,
    ) -> (String, anyhow::Error) {
        let pid = docker.pid().await;
        ctoken.cancel();
        let err = tokio::time::timeout(std::time::Duration::from_secs(10), run)
            .await
            .expect("prepare ignored the cancellation")
            .expect("prepare panicked")
            .expect_err("a cancelled prepare cannot succeed");
        (pid, err)
    }

    /// The start path end to end, against a client rather than a daemon: one
    /// `docker run` and one `inspect` for the environment however many targets
    /// enter it, each enters with the image's `PATH` behind its own, and the
    /// container is gone once heph is done with the runner.
    async fn a_container_is_started_once_and_entered_with_the_images_path(way: Way) {
        let docker = FakeDocker::new("__never__");
        let (runner, _plugin) = way(OciRunner::new().into());
        let ctoken = std::sync::Arc::new(hcore::hasync::StdCancellationToken::new());
        for _ in 0..2 {
            let rewrite = spawn_prepare(&runner, docker.config(), &ctoken)
                .await
                .expect("prepare panicked")
                .expect("prepare");
            assert!(
                rewrite
                    .args
                    .windows(2)
                    .any(|w| w == [OsString::from("-e"), "PATH=/sandbox/bin:/image/bin".into()]),
                "{:?}",
                rewrite.args
            );
            assert!(
                rewrite.args.contains(&OsString::from("cid1")),
                "{:?}",
                rewrite.args
            );
        }
        let calls = docker.calls();
        assert_eq!(
            calls.iter().filter(|c| c.starts_with("run ")).count(),
            1,
            "{calls:?}"
        );
        assert_eq!(
            calls.iter().filter(|c| c.starts_with("inspect ")).count(),
            1,
            "{calls:?}"
        );

        let ended = tokio::task::spawn_blocking(move || runner.shutdown());
        ended.await.expect("shutdown panicked");
        assert_eq!(docker.calls().last().expect("calls"), "rm -f cid1");
    }

    /// Enter a container with the `mounts` of a `runner.json` for each of
    /// `seeing` in turn, and return what `docker run` was called with and the
    /// container that each one entered.
    async fn entered(way: Way, mounts: &[&str], seeing: &[&[&str]]) -> (Vec<String>, Vec<String>) {
        let docker = FakeDocker::new("__never__");
        let (runner, _plugin) = way(OciRunner::new().into());
        let ctoken = std::sync::Arc::new(hcore::hasync::StdCancellationToken::new());
        let mut config = docker.config();
        config["mounts"] = serde_json::json!(mounts);
        config["run_args"] = serde_json::json!(["--user", "1"]);
        let mut containers = Vec::new();
        for dirs in seeing {
            let rewrite = spawn_prepare_seeing(dirs, &runner, config.clone(), &ctoken)
                .await
                .expect("prepare panicked")
                .expect("prepare");
            let args = rewrite.args.iter().map(|a| a.to_string_lossy());
            containers.extend(args.filter(|a| a.starts_with("cid")).map(String::from));
        }
        let mut runs = docker.calls();
        runs.retain(|c| c.starts_with("run "));
        (runs, containers)
    }

    /// The `docker run` of a container with `mounts`, as [`FakeDocker`] logs it.
    fn run_with(mounts: &[&str]) -> String {
        let mounts: String = mounts.iter().map(|m| format!("-v {m}:{m} ")).collect();
        format!("run -d --rm {mounts}--user 1 x@sha256:abc sh -c while :; do sleep 3600; done")
    }

    /// Where heph names no directory, the `mounts` are the only ones there
    /// are, each as it is written.
    async fn reads_mounts(way: Way) {
        let mounts = ["/ws", "/ws/.heph", "/x/../y"];
        let (runs, containers) = entered(way, &mounts, &[&[]]).await;
        assert_eq!(runs, [run_with(&mounts)]);
        assert_eq!(containers, ["cid1"]);
    }

    /// One `runner.json` can be read by two workspaces, a cached one by two
    /// checkouts: each set of directories has its own container.
    async fn pool_key_has_visible_dirs(way: Way) {
        let (a, b): (&[&str], &[&str]) = (&["/a", "/a/.heph"], &["/b", "/b/.heph"]);
        let (runs, containers) = entered(way, &[], &[a, b, a, b]).await;
        assert_eq!(runs, [run_with(a), run_with(b)]);
        assert_eq!(containers, ["cid1", "cid2", "cid1", "cid2"]);
    }

    /// A directory that heph names is mounted once, however the `mounts`
    /// spell it, and what only they name is still mounted, after it.
    async fn visible_dir_wins(way: Way) {
        let mounts = [
            "/ws/",
            "/other/",
            "/x/../ws",
            "/ws/./.heph",
            "/ws/sub",
            "/ws",
        ];
        let (runs, _) = entered(way, &mounts, &[&["/ws", "/ws/.heph"]]).await;
        assert_eq!(
            runs,
            [run_with(&["/ws", "/ws/.heph", "/other/", "/ws/sub"])]
        );
    }

    /// Ctrl-C reaches a hung `docker run`: `prepare` returns a cancellation
    /// promptly, and the client it started is killed and reaped rather than
    /// left behind.
    async fn a_hung_docker_call_stops_on_cancellation(way: Way) {
        let docker = FakeDocker::new("run");
        let (runner, _plugin) = way(OciRunner::new().into());
        let ctoken = std::sync::Arc::new(hcore::hasync::StdCancellationToken::new());
        let run = spawn_prepare(&runner, docker.config(), &ctoken);
        let (pid, err) = cancel_the_hung_call(&docker, run, &ctoken).await;
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        gone(&pid).await;
    }

    /// A cancel after `docker run` started the container, while its `PATH` is
    /// read, removes the container: it is not in the live table yet, so
    /// `shutdown` would never reach it and it would run forever.
    async fn a_start_cancelled_once_the_container_is_up_removes_it(way: Way) {
        let docker = FakeDocker::new("inspect");
        let (runner, _plugin) = way(OciRunner::new().into());
        let ctoken = std::sync::Arc::new(hcore::hasync::StdCancellationToken::new());
        let run = spawn_prepare(&runner, docker.config(), &ctoken);
        let (pid, err) = cancel_the_hung_call(&docker, run, &ctoken).await;
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        gone(&pid).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !docker.calls().iter().any(|c| c == "rm -f cid1") {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_elapsed| panic!("the container was left running: {:?}", docker.calls()));
    }

    /// The same, when the cancellation arrives as the future being dropped.
    async fn a_hung_docker_call_dies_with_its_dropped_future(way: Way) {
        let docker = FakeDocker::new("run");
        let (runner, _plugin) = way(OciRunner::new().into());
        // Never cancelled: only the drop reaches the call.
        let ctoken = std::sync::Arc::new(hcore::hasync::StdCancellationToken::new());
        let run = spawn_prepare(&runner, docker.config(), &ctoken);

        let pid = docker.pid().await;
        run.abort();
        let joined = tokio::time::timeout(std::time::Duration::from_secs(10), run)
            .await
            .expect("the aborted prepare was never dropped");
        assert!(
            joined
                .as_ref()
                .is_err_and(tokio::task::JoinError::is_cancelled),
            "{joined:?}"
        );
        gone(&pid).await;
    }

    /// `route_to_client` on a task of its own, for a loopback listener and a
    /// host-network container, so the daemon is asked.
    fn spawn_route(
        runner: &std::sync::Arc<dyn ExecRunner>,
        docker: &FakeDocker,
        ctoken: &std::sync::Arc<hcore::hasync::StdCancellationToken>,
    ) -> tokio::task::JoinHandle<ClientRoute> {
        let mut config = docker.config();
        config["run_args"] = serde_json::json!(["--network=host"]);
        let (runner, ctoken) = (runner.clone(), ctoken.clone());
        tokio::spawn(async move {
            let ctx = RunnerCtx {
                addr: "//tools:oci",
                fingerprint: "f",
                config: &config,
                visible_dirs: &[],
                request_id: None,
                ctoken: ctoken.as_ref(),
                tty: false,
            };
            let endpoint =
                ClientEndpoint::Loopback(std::net::SocketAddr::from(([127, 0, 0, 1], 9)));
            runner.route_to_client(&ctx, &endpoint).await
        })
    }

    /// A daemon that never answers `docker info` is no route once the
    /// deadline passes, saying so, and its client is killed: the run is
    /// refused, not hung.
    ///
    /// On a busy machine the deadline can kill the client before it recorded
    /// its pid, which leaves no process to check. The refusal is checked all
    /// the same, and a fresh client is asked again with twice the time.
    async fn a_silent_daemon_is_no_route_once_the_deadline_passes(way: Way) {
        for deadline_ms in [300, 600, 1_200, 2_400, 4_800, 9_600] {
            let deadline = std::time::Duration::from_millis(deadline_ms);
            let docker = FakeDocker::new("info");
            let runner = std::sync::Arc::new(OciRunner::with_info_deadline(deadline));
            let ctoken = std::sync::Arc::new(hcore::hasync::StdCancellationToken::new());
            let (reached, _plugin) = way(runner.clone());
            let asked = spawn_route(&reached, &docker, &ctoken);

            let route = tokio::time::timeout(deadline + std::time::Duration::from_secs(10), asked)
                .await
                .expect("the deadline did not stop `docker info`")
                .expect("route_to_client panicked");
            match route {
                ClientRoute::Unreachable { reason } => assert!(
                    reason.contains(&format!("daemon did not answer within {}", human(deadline))),
                    "{reason}"
                ),
                other => panic!("a silent daemon is no route: {other:?}"),
            }
            // No answer is not remembered: the next run asks again.
            assert!(runner.daemons.lock().expect("lock").is_empty());

            if let Some(pid) = docker.recorded_pid() {
                gone(&pid).await;
                return;
            }
        }
        panic!("the fake docker never started");
    }

    /// The run's cancel stops a hung `docker info` at once, long before its
    /// deadline, and kills the client.
    async fn a_cancel_stops_the_daemon_question(way: Way) {
        let docker = FakeDocker::new("info");
        let (runner, _plugin) = way(OciRunner::new().into());
        let ctoken = std::sync::Arc::new(hcore::hasync::StdCancellationToken::new());
        let asked = spawn_route(&runner, &docker, &ctoken);

        let pid = docker.pid().await;
        ctoken.cancel();
        // Well inside the 10s deadline: only the cancel can have ended it.
        let route = tokio::time::timeout(std::time::Duration::from_secs(5), asked)
            .await
            .expect("route_to_client ignored the cancellation")
            .expect("route_to_client panicked");
        match route {
            ClientRoute::Unreachable { reason } => {
                assert!(reason.contains("cancelled"), "{reason}")
            }
            other => panic!("a cancelled question is no route: {other:?}"),
        }
        gone(&pid).await;
    }
}
