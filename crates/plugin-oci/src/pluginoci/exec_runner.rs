//! The `oci` exec runner: hold one container open per environment and run each
//! target in it with `docker exec`.
//!
//! # Why this is a runner and not a `session` config
//!
//! The builtin `session` runner can also hold a container open, with a
//! `docker run` launch. For a container it has two costs:
//!
//! - **The heph binary has to run inside the image.** `session` launches
//!   `heph __runner-agent` *in* the environment, so the container needs heph's
//!   own binary bind-mounted in and executable there. On macOS it is not: the
//!   host binary is Darwin and the image is Linux. `docker exec` needs nothing
//!   of heph inside the image.
//! - **A `session` launch argv is static.** It is fixed when the runner target
//!   is built, so it cannot carry anything that differs per exec, such as the
//!   cwd of the target. The agent has to receive the spec through a socket.
//!   `docker exec -w <cwd>` states it directly.
//!
//! # Terminal
//!
//! `docker exec` connects the target's stdio through the daemon. It does not
//! give the target heph's PTY slave: the docker *client* owns the slave. So
//! a target on a terminal (`RunnerCtx::tty`: a `--shell`, or an entrypoint run
//! on the caller's terminal) enters with `-i -t`, and the tool gets a terminal
//! that the daemon allocates. Typed input reaches it. A resize reaches the
//! client as `SIGWINCH` (it is in the terminal's foreground process group), and
//! the client forwards the size to the container's tty.
//!
//! The line discipline stays docker's. The terminal is the container's, so its
//! termios are the daemon's defaults, not the caller's, which the driver copies
//! onto its own PTY. The `session` runner has the same limit: its agent can
//! pass descriptors only to a process that the container's `docker run`
//! already started, not to one that the daemon attaches later. Further reading:
//! `docs/EXEC_RUNNERS.md`.
//!
//! # Paths
//!
//! Every absolute path in the rewritten spec is a host path that the driver
//! already computed: `$OUT`, `SRC_*`, tool symlinks. The workspace root and
//! heph's home are therefore bind-mounted **at the same paths inside**. A mount
//! at another path would leave targets with paths that do not exist, so the
//! config has no way to ask for one in `mounts`.

use super::container_network::{CaFiles, Calls, Found, NETWORK_LIMIT, Seen, Skipped};
use super::docker_cli::{DeadlineExceeded, docker_output, docker_output_within, human};
use anyhow::Context as _;
use futures::future::Either;
use hcore::hasync::Cancellable;
use hcore::paths::lexical;
use hexecrunner::SpecRewrite;
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::machine::table::MAIN_CA_VAR;
use hexecrunner::registry::{ExecRunner, HostRoute, Network, RunnerCtx};
use hplugin::error::CancelledError;
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
/// An allowlist, separate from the target's environment: the target's goes
/// inside via `-e`, and this is only what the client process itself reads.
/// Passing everything would put the developer's own environment into a spawn
/// whose cache key claims the container's.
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
/// no `PATH` to be found on. The sandbox `PATH` that a driver supplies is the
/// *target's*, which does not say where this host keeps docker. This process
/// has the host's `PATH`, so it resolves the name.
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
/// The builtin session pool also uses the first two as its key, for the same
/// reason: a rebuilt image moves the fingerprint, so the next exec gets a new
/// container, not the stale one. The directories are a container's mounts, and
/// a target can only enter a container that has its own.
type Key = (String, String, Vec<PathBuf>);

/// What a container's own CA certificates are kept for: the `docker` binary, the ID
/// of the image, the `run_args` and the `mounts`. The last two can put other files
/// over those of the image.
type CasKey = (String, String, Vec<String>, Vec<String>);

/// A container held open for one [`Key`].
#[derive(Clone)]
struct Live {
    id: String,
    docker: String,
    /// The ID of the image, or `None` if it could not be read.
    image: Option<String>,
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
    /// [`ExecRunner::route_to_client`]. Only an answer is kept: after a
    /// failure, the next run asks again.
    daemons: Mutex<HashMap<String, Daemon>>,
    /// How long `docker info` has to answer: [`DOCKER_INFO_DEADLINE`], and
    /// shorter in tests.
    info_deadline: std::time::Duration,
    /// A directory in heph's home, for the file that a container has to read
    /// ([`ExecRunner::network`]).
    dir_in_home: PathBuf,
    /// The `DOCKER_HOST` of this process, which the docker client gets too.
    docker_host: Option<OsString>,
    /// How long the docker calls for one [`ExecRunner::network`] may take:
    /// [`NETWORK_LIMIT`], and another time in tests.
    network_limit: Duration,
    /// The CA bundles that were found, as PEM.
    cas: Mutex<HashMap<CasKey, Vec<u8>>>,
}

/// What a daemon says of itself in `docker info`, for whether a container
/// on the host network shares this host's loopback.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Daemon {
    /// The daemon's host name (`Name`): this host's when the daemon runs
    /// here, the VM's (`docker-desktop`, `orbstack`, `colima`) when it does
    /// not.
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
/// or `--net` whose value is `host`, joined with `=` or as the next argument.
/// The last one given decides, as docker reads a repeated flag. This does not
/// know which flags take a value, so the value of another flag (a `-e`) that
/// looks like `--network` is read as one.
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

/// How long `docker info` has to answer. A live daemon answers this query at
/// once. One that has not answered in this time is hung (a stuck Docker
/// Desktop VM, a `DOCKER_HOST=ssh://` to a host that went away).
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
/// on this host, named `this_host`. `daemon` asks the daemon about itself. It
/// is awaited only when the answer depends on it: for a loopback listener and
/// a host-network container.
///
/// - The helper socket: never. Neither the socket nor heph's binary is
///   mounted into the container.
/// - A loopback listener: only when the container has the host's network
///   and the daemon runs on this host, as root. A daemon in a VM gives a
///   host-network container the loopback of the VM, and a rootless daemon
///   gives it the loopback of its own namespace. When the daemon cannot be
///   asked, or does not answer in time, there is no route.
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

impl OciRunner {
    /// `dir_in_home` is a directory that exists, heph's home or one in it. The
    /// runner writes small files there and deletes them.
    #[must_use]
    pub fn new(dir_in_home: impl Into<PathBuf>) -> Self {
        Self {
            live: Mutex::new(HashMap::new()),
            starting: tokio::sync::Mutex::new(()),
            daemons: Mutex::new(HashMap::new()),
            info_deadline: DOCKER_INFO_DEADLINE,
            dir_in_home: dir_in_home.into(),
            docker_host: std::env::var_os("DOCKER_HOST"),
            network_limit: NETWORK_LIMIT,
            cas: Mutex::new(HashMap::new()),
        }
    }

    fn live(&self, key: &Key) -> anyhow::Result<Option<Live>> {
        let live = self
            .live
            .lock()
            .map_err(|_poisoned| anyhow::anyhow!("oci runner container table poisoned"))?;
        Ok(live.get(key).cloned())
    }

    /// The docker calls of one question, whose time starts now.
    fn calls<'a>(&self, ctx: &RunnerCtx<'a>, cfg: &'a OciConfig) -> Calls<'a> {
        Calls {
            docker: &cfg.docker,
            ctoken: ctx.ctoken,
            deadline: Instant::now() + self.network_limit,
        }
    }

    /// The CAs of `container`, which has the CA files `files`, as PEM. They are empty
    /// if none of these is a list of certificates. If the container's own
    /// [`MAIN_CA_VAR`] names no such list, heph warns, because it replaces the value.
    ///
    /// The result is kept for the other containers with the same files.
    async fn cas_of(
        &self,
        calls: &Calls<'_>,
        container: &Live,
        cfg: &OciConfig,
        files: &CaFiles,
    ) -> anyhow::Result<Vec<u8>> {
        let key: Option<CasKey> = container.image.clone().map(|image| {
            let (args, mounts) = (cfg.run_args.clone(), cfg.mounts.clone());
            (cfg.docker.clone(), image, args, mounts)
        });
        if let Some(key) = &key
            && let Ok(known) = self.cas.lock()
            && let Some(pem) = known.get(key)
        {
            return Ok(pem.clone());
        }
        let (pem, skipped) = calls.cas_of(&container.id, files).await?;
        if let Some(Skipped { path, why }) = skipped {
            tracing::warn!(
                image = cfg.image,
                variable = MAIN_CA_VAR,
                path = %path.to_string_lossy(),
                reason = %format!("{why:#}"),
                "skipped a CA file that a variable of the container names; its targets get a \
                 file without these CAs in that variable"
            );
        }
        if pem.is_empty() {
            tracing::debug!(
                container = container.id,
                "found no CA bundle in the container; its targets get the CAs of this machine \
                 and the public ones"
            );
        }
        if let Some(key) = key
            && let Ok(mut known) = self.cas.lock()
        {
            known.insert(key, pem.clone());
        }
        Ok(pem)
    }

    /// What the daemon `docker` reaches says of itself (`docker info`),
    /// cached per binary once it answered.
    ///
    /// The call does not block the runtime's workers, and `ctoken` stops it (see
    /// [`docker_output`]). It has [`Self::info_deadline`] to answer, so a hung
    /// daemon does not hang the run.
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
    /// It starts detached, with a command that does nothing and never exits.
    /// The container is only a place to exec into, and an image whose own
    /// `CMD` exits at once would leave nothing to exec into. The command
    /// replaces the image's `CMD`, not its `ENTRYPOINT`.
    ///
    /// Every `docker` call here stops on the run's cancellation (see
    /// [`docker_output`]). A cancel that lands after `docker run` started the
    /// container removes it again, so a stopped start leaves nothing running
    /// that `shutdown` does not know about.
    async fn container(&self, ctx: &RunnerCtx<'_>, cfg: &OciConfig) -> anyhow::Result<Live> {
        let key = key_of(ctx);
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
        // Not `sleep infinity`: busybox and coreutils disagree about
        // `infinity`. The loop needs a shell, which a `FROM scratch` image does
        // not have, but an image with no shell cannot host a build anyway.
        args.push("sh".into());
        args.push("-c".into());
        args.push("while :; do sleep 3600; done".into());

        // A cancel that kills the client during the start can leave a container
        // that the daemon created but whose id it never printed, so nothing
        // here can remove it. This can happen only while the daemon creates and
        // starts the container, not during the image pull.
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
        let (image, path) = image_of(&cfg.docker, &id, ctx.ctoken)
            .await
            .with_context(|| format!("oci runner {}: inspect container {id}", ctx.addr))?;
        let live = Live {
            id: id.clone(),
            docker: cfg.docker.clone(),
            image,
            path,
        };
        self.live
            .lock()
            .map_err(|_poisoned| anyhow::anyhow!("oci runner container table poisoned"))?
            .insert(key, live.clone());
        started.recorded();
        Ok(live)
    }
}

/// The host directories that a container has at the same paths inside: those
/// that heph names for this run, then the other `mounts` of the `runner.json`.
/// With no `visible_dirs`, these are the `mounts` as they are.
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

/// A container that `docker run` started and that the live table does not hold
/// yet.
///
/// If the start is cancelled or its future is dropped, this is dropped before
/// [`recorded`](Self::recorded). It then removes the container, which
/// `shutdown` could not reach. The removal runs on a thread of its own, because
/// a drop must not wait on a daemon. It is best-effort, like `shutdown`'s.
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
/// Separate from [`OciRunner::prepare`], which needs a running container, so
/// that a test can check the argv without a daemon. The argv decides what the
/// target sees.
fn exec_args(
    id: &str,
    image_path: Option<&OsStr>,
    tty: bool,
    rewrite: SpecRewrite,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["exec".into()];
    if tty {
        // The docker client owns heph's PTY slave, so only the daemon can give
        // the tool a terminal. `-t` has it allocate one, `-i` attaches stdin to
        // it. A resize sends SIGWINCH to the terminal's foreground process
        // group. The client is in that group: it leads the group on heph's PTY,
        // and shares heph's group on an inherited terminal. It forwards the new
        // size to the container's tty, so the tool inside follows the resize.
        //
        // A captured run gets neither: a tool that sees a terminal changes its
        // output (colour, progress bars, `\r\n`), and nobody is there to read
        // it.
        args.push("-i".into());
        args.push("-t".into());
    }
    args.push("-w".into());
    args.push(rewrite.cwd.into_os_string());
    for (k, v) in &rewrite.env {
        args.push("-e".into());
        // `-e KEY=VALUE` as one argument, so a value containing `=` or
        // whitespace survives: docker splits on the first `=` only.
        let mut kv = k.clone();
        kv.push("=");
        if k == "PATH" {
            // `-e PATH` replaces the image's value. So the target's declared
            // tools and heph's builtins come first, and the image's directories
            // are added behind them. Without this, every target that declares a
            // tool would lose `/usr/bin` in a container.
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
/// The two can overlap: a target's tools can be under a mounted host path that
/// the image ships as well. A duplicate directory costs time on every `execvp`
/// that the target makes.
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

/// The ID of the image and the image's `PATH`, read from the running container's
/// config.
///
/// The `PATH` is read from the container, not from the image, because `docker run`
/// arguments (`--env`) can override the image's value. This is best-effort: if
/// the value cannot be read, the target's `PATH` lacks the image's own
/// directories, which is better than a failed build.
///
/// The only `Err` is a cancellation.
async fn image_of(
    docker: &str,
    id: &str,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<(Option<String>, Option<OsString>)> {
    let inspected = docker_output(
        docker,
        [
            "inspect",
            "--format",
            "{{println .Image}}{{range .Config.Env}}{{println .}}{{end}}",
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
            return Ok((None, None));
        }
    };
    let out = String::from_utf8_lossy(&out.stdout);
    let (image, env) = out.split_once('\n').unwrap_or((&out, ""));
    let path = env
        .lines()
        .find_map(|l| l.strip_prefix("PATH="))
        .filter(|v| !v.is_empty())
        .map(OsString::from);
    Ok((Some(image.to_string()).filter(|i| !i.is_empty()), path))
}

fn key_of(ctx: &RunnerCtx<'_>) -> Key {
    (
        ctx.addr.to_string(),
        ctx.fingerprint.to_string(),
        ctx.visible_dirs.to_vec(),
    )
}

fn config_of(ctx: &RunnerCtx<'_>) -> anyhow::Result<OciConfig> {
    OciConfig::deserialize(ctx.config)
        .map_err(|e| anyhow::anyhow!("oci runner {}: parse config: {e}", ctx.addr))
}

#[async_trait::async_trait]
impl ExecRunner for OciRunner {
    fn name(&self) -> &str {
        RUNNER_NAME
    }

    /// The container's environment is not visible from this process, so the
    /// driver's fallback `PATH` must not replace the container's.
    fn supplies_environment(&self) -> bool {
        true
    }

    /// The workspace and heph's home, which holds every sandbox, are
    /// bind-mounted as directories at the same paths. So a rename over a
    /// presented file inside them reaches the container.
    fn pins_presented_files(&self) -> bool {
        false
    }

    fn host_route(&self) -> Option<&dyn HostRoute> {
        Some(self)
    }

    /// Start the container, which [`prepare`](Self::prepare) then enters.
    ///
    /// With a daemon on another machine, this starts nothing: [`network`](Self::network)
    /// answers without a container, and `prepare` starts it for a target.
    async fn start(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<()> {
        let cfg = config_of(ctx)?;
        if self.live(&key_of(ctx))?.is_some() {
            return Ok(());
        }
        let endpoint = self.calls(ctx, &cfg);
        let endpoint = endpoint.endpoint(self.docker_host.as_deref()).await;
        // After a failure, the container starts as for any target, and `network`
        // reports the failure.
        if matches!(endpoint, Ok(Found::OtherMachine)) {
            return Ok(());
        }
        self.container(ctx, &cfg).await.map(drop)
    }

    /// The container runs for this machine if the daemon is on a unix socket
    /// and the container reads a file that this process just wrote (see
    /// [`container_network`](super::container_network)). The answer then has the
    /// CAs of the container: its system bundle and the file that its own
    /// [`MAIN_CA_VAR`] names.
    ///
    /// With a daemon elsewhere, this starts no container.
    async fn network(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
        let cfg = config_of(ctx)?;
        let mut calls = self.calls(ctx, &cfg);
        match calls.endpoint(self.docker_host.as_deref()).await? {
            Found::ThisMachine => {}
            Found::OtherMachine => return Ok(Network::OtherMachine),
            Found::Unknown(why) => return Ok(Network::unknown(why)),
        }

        let before = Instant::now();
        let container = self.container(ctx, &cfg).await?;
        // heph has usually started it already (`start`). If not, its start must not
        // use up the time of the questions.
        calls.deadline += before.elapsed();

        // The container has its mounts at the same paths, but no other file.
        let dir = self.dir_in_home.as_path();
        if !mounted(ctx.visible_dirs, &cfg.mounts).any(|mount| dir.starts_with(mount)) {
            return Ok(Network::unknown("the container does not have heph's home"));
        }
        let files = match calls.look_inside(&container.id, dir).await? {
            Seen::ThisMachine(files) => files,
            Seen::Unknown(why) => return Ok(Network::unknown(why)),
        };
        let cas = self.cas_of(&calls, &container, &cfg, &files).await?;
        Ok(Network::this_machine(cas))
    }

    async fn prepare(
        &self,
        ctx: &RunnerCtx<'_>,
        rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        let cfg = config_of(ctx)?;
        let container = self.container(ctx, &cfg).await?;

        // `docker exec`, not a new `docker run`: it takes the cwd and the
        // environment of each target, and to enter a container that is already
        // up is cheap.
        let args = exec_args(&container.id, container.path.as_deref(), ctx.tty, rewrite);
        tracing::debug!(
            runner = ctx.addr,
            container = %container.id,
            tty = ctx.tty,
            "entering the container with `docker exec`"
        );

        Ok(SpecRewrite {
            program: resolve_docker(&cfg.docker)?,
            args,
            // The client's own environment. The target's is already in the `-e`
            // arguments above. On the docker client, the target's variables do
            // nothing, and the client would lack those it needs to find the
            // daemon.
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
    /// A target reaches a loopback listener only when the container shares this
    /// host's network. Its `run_args` give it the host's (`--network=host`),
    /// and its daemon runs on this host. In a VM (Docker Desktop, OrbStack,
    /// Colima), the host network is the VM's. A target never reaches the helper
    /// socket: neither the socket nor heph's binary is mounted into the
    /// container.
    ///
    /// The daemon is asked only for a host-network config, and its answer is
    /// kept per `docker` binary. The run's cancellation and a deadline limit
    /// the call (see [`route_for`], [`DOCKER_INFO_DEADLINE`]).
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
    use hexecrunner::machine::certs;
    use std::sync::Arc;

    fn ctx_config(json: serde_json::Value) -> OciConfig {
        serde_json::from_value(json).expect("parse")
    }

    /// Arguments that only look like a request for the host's network are not
    /// read as one.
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
            // A flag without its value says nothing.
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

    /// The answer of `docker info` must hold the daemon's name. The daemon is
    /// rootless only with a `name=rootless` security option.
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

    /// Only a host-network container whose daemon runs on this host as root
    /// reaches a loopback listener directly. No container reaches the helper
    /// socket. The daemon is asked only when the answer depends on it.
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

    /// In the `PATH` that the target gets inside the container, its declared
    /// tools and heph's builtins come first. The image's own directories are
    /// still there behind them.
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

    /// The docker flags: everything before the container id.
    fn docker_flags(args: &[OsString]) -> &[OsString] {
        let id_at = args.iter().position(|a| a == "deadbeef").expect("id");
        &args[..id_at]
    }

    /// A `--shell` needs a terminal for the tool. The docker client owns heph's
    /// PTY slave, so the terminal comes from the daemon: `-t` allocates one and
    /// `-i` attaches stdin to it. Both are docker flags, before the container
    /// id. The tool's own argv follows the id, unchanged.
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
    /// (colour, progress bars, `\r\n`), and nobody is there to read it.
    #[test]
    fn a_captured_run_enters_without_a_terminal() {
        let args = exec_args("deadbeef", None, false, shell_rewrite());
        let flags = docker_flags(&args);
        assert!(!flags.contains(&OsString::from("-t")), "-t in {args:?}");
        assert!(!flags.contains(&OsString::from("-i")), "-i in {args:?}");
    }

    /// `-e PATH` replaces the image's value. If the image's own directories were
    /// not added behind what the target carries, every target that declares a
    /// tool would lose `/usr/bin` in a container.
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

    /// The workspace is mounted at the same path inside, so a tool directory can
    /// be in both. A duplicate costs a wasted `stat` on every `execvp` that the
    /// target makes.
    #[test]
    fn a_directory_in_both_is_not_repeated() {
        let joined = join_path_values(
            OsStr::new("/sandbox/bin:/usr/bin"),
            Some(OsStr::new("/usr/bin:/bin")),
        );
        assert_eq!(joined, OsString::from("/sandbox/bin:/usr/bin:/bin"));
    }

    /// When the image's `PATH` cannot be read, the target keeps exactly what it
    /// carried, and the build does not fail.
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

    /// A typo in a runner config must fail at parse, not silently do nothing.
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

    /// Runs each of these tests twice: with the runner itself, and with the
    /// runner as heph gets it over the plugin interface.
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
        only_a_unix_socket_leads_to_this_machine
        a_container_that_does_not_read_the_file_gives_the_reason
        a_docker_call_that_fails_is_no_answer
        the_file_for_the_container_is_deleted_however_the_question_ends
        an_answer_has_the_bundle_of_its_own_image
        what_is_no_bundle_is_skipped
        the_file_that_the_containers_own_variable_names_is_added
        a_bundle_is_read_once_for_the_same_files
        the_start_starts_nothing_on_another_machine
        the_start_is_shared_and_reports_its_failure
    }

    /// heph's home in the tests whose runner writes nothing there.
    const HOME: &str = "/ws/.heph";

    /// A fake `docker` client: a script that logs each call's arguments to
    /// `calls` and answers by subcommand. `hang` is the shell pattern of the
    /// subcommands that never answer, like a stuck Docker Desktop VM or a
    /// `DOCKER_HOST=ssh://` to a dead host. Such a call records its pid and then
    /// `exec`s the sleep, so the pid that it records is the process a kill must
    /// reach. Containers are `cid1`, `cid2`… in the order of their starts.
    ///
    /// Its daemon is on a unix socket, and a container runs its commands on this
    /// machine, without the CA variable of this machine. A file `on-<subcommand>` beside the client replaces an answer. The
    /// images have only the files of [`FakeDocker::put`], and each of them is a
    /// link. A command in a container gets the path of such a file on this
    /// machine, in place of an argument below `/etc`.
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
                     [ -e '{dir}/on-'\"$1\" ] && . '{dir}/on-'\"$1\"\n\
                     case \"$1\" in\n\
                     {hang}) echo $$ > '{pid}.tmp'; mv '{pid}.tmp' '{pid}'; exec sleep 60 ;;\n\
                     run) id=cid$(grep -c '^run ' '{calls}'); echo $id\n\
                       for a; do case \"$a\" in *@sha256:*) echo \"$a\" > '{dir}/'$id\n\
                         cat '{dir}/env-'\"$a\" >> '{dir}/env-'$id 2>/dev/null ;; esac; done\n\
                       for a; do case \"$last\" in -e) echo \"export '$a'\" >> '{dir}/env-'$id ;; esac\n\
                         last=$a; done; exit 0 ;;\n\
                     inspect) for id; do :; done\n\
                       cat '{dir}/'$id; echo HOME=/root; echo PATH=/image/bin ;;\n\
                     context) echo unix:///run/docker.sock ;;\n\
                     exec) read image < '{dir}/'$2\n\
                       unset {MAIN_CA_VAR}\n\
                       [ ! -e '{dir}/env-'$2 ] || . '{dir}/env-'$2\n\
                       shift 2\n\
                       for a; do shift\n\
                         case \"$a\" in /etc/*) a='{dir}/files/'$image$a ;; esac\n\
                         set -- \"$@\" \"$a\"\n\
                       done\n\
                       exec \"$@\" ;;\n\
                     cp) [ \"$2\" = -L ] || exit 1\n\
                       exec cat \"${{3#*:}}\" ;;\n\
                     esac\n",
                    calls = calls.display(),
                    pid = pid.display(),
                    dir = dir.path().display(),
                ),
            )
            .expect("write the fake docker");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("make the fake docker executable");
            Self { dir }
        }

        /// From now on, `subcommand` runs the shell script `script` first.
        fn on(&self, subcommand: &str, script: &str) {
            let path = self.dir.path().join(format!("on-{subcommand}"));
            std::fs::write(path, script).expect("write a fake answer");
        }

        /// The `ENV` of the image `image` has the variable `name`.
        fn env(&self, image: &str, name: &str, value: &str) {
            use std::io::Write as _;
            let path = self.dir.path().join(format!("env-{image}"));
            let file = std::fs::File::options()
                .create(true)
                .append(true)
                .open(path);
            writeln!(file.expect("open"), "export '{name}={value}'").expect("write");
        }

        /// The image `image` has the file `content` at the absolute `path`. Returns
        /// where a command in the container finds it, if `path` is not below `/etc`.
        fn put(&self, image: &str, path: &str, content: impl AsRef<[u8]>) -> String {
            let content = content.as_ref();
            let file = self.dir.path().join(format!("files/{image}{path}"));
            std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            let mut tar = tar::Builder::new(Vec::new());
            tar.append_data(&mut header, "bundle", content)
                .expect("append");
            std::fs::write(&file, tar.into_inner().expect("tar")).expect("write");
            file.to_str().expect("UTF-8").to_string()
        }

        /// How many calls of `subcommand` there were.
        fn count(&self, subcommand: &str) -> usize {
            let start = format!("{subcommand} ");
            let calls = self.calls();
            calls.iter().filter(|c| c.starts_with(&start)).count()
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
                fingerprint: &config.to_string(),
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

    /// However many targets enter an environment, there is one `docker run` and
    /// one `inspect` for it. Each target enters with the image's `PATH` behind
    /// its own, and the container is gone once heph is done with the runner.
    async fn a_container_is_started_once_and_entered_with_the_images_path(way: Way) {
        let docker = FakeDocker::new("__never__");
        let (runner, _plugin) = way(OciRunner::new(HOME).into());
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
        let (runner, _plugin) = way(OciRunner::new(HOME).into());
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
    /// promptly, and the client that it started is killed and reaped.
    async fn a_hung_docker_call_stops_on_cancellation(way: Way) {
        let docker = FakeDocker::new("run");
        let (runner, _plugin) = way(OciRunner::new(HOME).into());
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
        let (runner, _plugin) = way(OciRunner::new(HOME).into());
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

    /// When the future of a hung `docker run` is dropped, its client is killed.
    async fn a_hung_docker_call_dies_with_its_dropped_future(way: Way) {
        let docker = FakeDocker::new("run");
        let (runner, _plugin) = way(OciRunner::new(HOME).into());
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

    /// When a daemon never answers `docker info`, there is no route once the
    /// deadline passes. The refusal says so, the client is killed, and the run
    /// does not hang.
    ///
    /// On a busy machine the deadline can kill the client before it records
    /// its pid, which leaves no process to check. The test still checks the
    /// refusal, and asks a new client again with twice the time.
    async fn a_silent_daemon_is_no_route_once_the_deadline_passes(way: Way) {
        for deadline_ms in [300, 600, 1_200, 2_400, 4_800, 9_600] {
            let deadline = std::time::Duration::from_millis(deadline_ms);
            let docker = FakeDocker::new("info");
            let runner = std::sync::Arc::new(OciRunner {
                info_deadline: deadline,
                ..OciRunner::new(HOME)
            });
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
        let (runner, _plugin) = way(OciRunner::new(HOME).into());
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

    /// Two different bytes with the shape of a certificate, as PEM.
    const CA_1: &str = "-----BEGIN CERTIFICATE-----\nMAMwAQE=\n-----END CERTIFICATE-----\n";
    const CA_2: &str = "-----BEGIN CERTIFICATE-----\nMAMwAQI=\n-----END CERTIFICATE-----\n";
    const DEBIAN: &str = "/etc/ssl/certs/ca-certificates.crt";
    const FEDORA: &str = "/etc/pki/tls/certs/ca-bundle.crt";

    /// A runner that is asked for its network, and its heph's home.
    struct Asked {
        home: tempfile::TempDir,
        runner: Arc<dyn ExecRunner>,
        _plugin: Option<plugin_testkit::Loaded>,
    }

    impl Asked {
        /// heph's environment has the `DOCKER_HOST` `docker_host`.
        fn new(way: Way, docker_host: Option<&str>) -> Self {
            // No test waits for it, and a busy machine does not reach it.
            Self::within(way, docker_host, Duration::from_secs(60))
        }

        /// [`new`](Self::new), with `limit` for the docker calls of one answer.
        fn within(way: Way, docker_host: Option<&str>, limit: Duration) -> Self {
            let home = tempfile::tempdir().expect("tempdir");
            let (runner, _plugin) = way(Arc::new(OciRunner {
                docker_host: docker_host.map(OsString::from),
                network_limit: limit,
                ..OciRunner::new(home.path())
            }));
            Self {
                home,
                runner,
                _plugin,
            }
        }

        /// The files that the runner left in heph's home.
        fn left(&self) -> usize {
            std::fs::read_dir(self.home.path()).expect("read").count()
        }

        /// Ask on a task of its own. Start the container first if `start`.
        fn spawn(
            &self,
            config: serde_json::Value,
            start: bool,
            ctoken: &Arc<hcore::hasync::StdCancellationToken>,
        ) -> tokio::task::JoinHandle<anyhow::Result<Network>> {
            let (runner, ctoken) = (Arc::clone(&self.runner), Arc::clone(ctoken));
            let dirs = vec![self.home.path().to_path_buf()];
            tokio::spawn(async move {
                let ctx = RunnerCtx {
                    addr: "//tools:oci",
                    fingerprint: &config.to_string(),
                    config: &config,
                    visible_dirs: &dirs,
                    request_id: None,
                    ctoken: ctoken.as_ref(),
                    tty: false,
                };
                if start {
                    runner.start(&ctx).await?;
                }
                runner.network(&ctx).await
            })
        }

        async fn network(&self, config: serde_json::Value) -> Network {
            let ctoken = Arc::new(hcore::hasync::StdCancellationToken::new());
            let asked = self.spawn(config, false, &ctoken).await;
            asked.expect("network panicked").expect("network")
        }
    }

    /// The reason of a runner that cannot say.
    fn unknown(network: Network) -> String {
        match network {
            Network::Unknown { reason } => reason,
            other => panic!("{other:?}"),
        }
    }

    /// The CAs of this machine go to no daemon that a network leads to. Such a
    /// daemon gets no question and starts no container.
    async fn only_a_unix_socket_leads_to_this_machine(way: Way) {
        let here = Network::this_machine(Vec::new());
        let docker = FakeDocker::new("__never__");
        let asked = Asked::new(way, None).network(docker.config()).await;
        assert_eq!(asked, here);
        // An empty `DOCKER_HOST` is none to the docker client.
        let asked = Asked::new(way, Some("")).network(docker.config()).await;
        assert_eq!(asked, here);
        assert_eq!(docker.count("context"), 2);
        let host = Some("unix:///other.sock");
        let asked = Asked::new(way, host).network(docker.config()).await;
        assert_eq!(asked, here);
        assert_eq!(docker.count("context"), 2, "`DOCKER_HOST` wins");

        let docker = FakeDocker::new("__never__");
        for far in ["tcp://127.0.0.1:2375", "ssh://far"] {
            let asked = Asked::new(way, Some(far)).network(docker.config()).await;
            assert_eq!(asked, Network::OtherMachine, "{far}");
        }
        assert_eq!(docker.calls(), [""; 0]);
        docker.on("context", "echo ssh://far; exit");
        let asked = Asked::new(way, None).network(docker.config()).await;
        assert_eq!(asked, Network::OtherMachine);

        docker.on("context", "exit");
        let asked = Asked::new(way, None).network(docker.config()).await;
        let reason = unknown(asked);
        assert!(reason.contains("names no endpoint"), "{reason}");
        assert_eq!(docker.count("run"), 0);
    }

    /// A container does not see the file if its daemon is on another machine, or in a
    /// VM that does not share heph's home. heph cannot tell which, so the user gets
    /// the fact and the folder.
    async fn a_container_that_does_not_read_the_file_gives_the_reason(way: Way) {
        use std::os::unix::fs::PermissionsExt as _;
        let docker = FakeDocker::new("__never__");
        let asked = Asked::new(way, None);
        let locked = docker.dir.path().join("locked");
        std::fs::create_dir(&locked).expect("mkdir");
        let set_mode = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&locked, mode).expect("chmod");
        };
        set_mode(0o000);
        let unseen = "does not see the file that heph wrote in";
        // The runner's own script runs after an answer that does not exit.
        for (answer, says) in [
            ("rm \"$7\"".to_string(), unseen),
            ("echo another; exit".to_string(), unseen),
            ("exit 45".to_string(), "cannot read the files in"),
            (
                format!(
                    "set -- \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" \"$6\" '{}/home/file'",
                    locked.display()
                ),
                "cannot search",
            ),
        ] {
            docker.on("exec", &answer);
            let reason = unknown(asked.network(docker.config()).await);
            assert!(reason.contains(says), "{answer}: {reason}");
            let home = asked.home.path().to_str().expect("UTF-8");
            assert!(reason.contains(home), "{answer}: {reason}");
            assert_eq!(asked.left(), 0, "{answer}");
        }
        set_mode(0o755);
        assert_eq!(docker.count("cp"), 0);
    }

    /// heph keeps an answer and asks again after an error. So a docker call that
    /// fails once must not decide which CAs all targets of the runner get.
    async fn a_docker_call_that_fails_is_no_answer(way: Way) {
        let docker = FakeDocker::new("__never__");
        docker.put("x@sha256:abc", DEBIAN, CA_1);
        for (call, answer, says) in [
            ("context", "exec sleep 60", "did not answer"),
            ("exec", "exec sleep 60", "did not answer"),
            ("cp", "exec sleep 60", "did not answer"),
            ("context", "echo no daemon >&2; exit 1", "no daemon"),
            ("exec", "echo no daemon >&2; exit 1", "no daemon"),
            ("cp", "echo no daemon >&2; exit 1", "no daemon"),
        ] {
            let limit = Duration::from_secs(if answer.contains("sleep") { 2 } else { 60 });
            let asked = Asked::within(way, None, limit);
            let ctoken = Arc::new(hcore::hasync::StdCancellationToken::new());
            docker.on(call, answer);
            let failed = asked.spawn(docker.config(), true, &ctoken).await;
            let e = failed.expect("network panicked").expect_err(call);
            let e = format!("{e:#}");
            assert!(
                e.contains(&format!("docker {call}")) && e.contains(says),
                "{call}: {e}"
            );
            assert_eq!(asked.left(), 0, "{call}");

            docker.on(call, "");
            let again = asked.network(docker.config()).await;
            assert_eq!(again, Network::this_machine(CA_1.into()), "{call}");
        }
    }

    /// Without this, each stopped build leaves a file in heph's home.
    async fn the_file_for_the_container_is_deleted_however_the_question_ends(way: Way) {
        for cancel in [true, false] {
            let docker = FakeDocker::new("exec");
            let asked = Asked::new(way, None);
            let ctoken = Arc::new(hcore::hasync::StdCancellationToken::new());
            let question = asked.spawn(docker.config(), true, &ctoken);
            let pid = docker.pid().await;
            assert_eq!(asked.left(), 1, "the container has a file to read");
            if cancel {
                ctoken.cancel();
                let answer = question.await.expect("network panicked");
                let e = answer.expect_err("cancelled");
                assert!(hplugin::error::is_cancelled(&e), "{e:#}");
            } else {
                question.abort();
                drop(question.await);
            }
            gone(&pid).await;
            tokio::time::timeout(Duration::from_secs(10), async {
                while asked.left() > 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the file is still there");
        }
    }

    /// The targets of one image must not trust the CAs of another one.
    async fn an_answer_has_the_bundle_of_its_own_image(way: Way) {
        let docker = FakeDocker::new("__never__");
        docker.put("debian@sha256:1", DEBIAN, CA_1);
        docker.put("fedora@sha256:2", FEDORA, CA_2);
        let asked = Asked::new(way, None);
        for (image, cas) in [
            ("debian@sha256:1", CA_1),
            ("fedora@sha256:2", CA_2),
            ("scratch@sha256:3", ""),
        ] {
            let mut config = docker.config();
            config["image"] = image.into();
            let network = asked.network(config).await;
            assert_eq!(network, Network::this_machine(cas.into()), "{image}");
        }
    }

    /// heph refuses a whole answer whose CAs it cannot read.
    async fn what_is_no_bundle_is_skipped(way: Way) {
        let docker = FakeDocker::new("__never__");
        docker.put("x@sha256:abc", DEBIAN, "# no certificate\n");
        docker.put("other@sha256:1", DEBIAN, "# no certificate\n");
        docker.put("other@sha256:1", FEDORA, CA_2);
        let asked = Asked::new(way, None);
        let network = asked.network(docker.config()).await;
        assert_eq!(network, Network::this_machine(Vec::new()));
        let mut config = docker.config();
        config["image"] = "other@sha256:1".into();
        let network = asked.network(config).await;
        assert_eq!(network, Network::this_machine(CA_2.into()));
        assert_eq!(docker.count("cp"), 3, "only files that exist are copied");
    }

    /// The certificates in an answer.
    fn cas_in(network: Network) -> Vec<Vec<u8>> {
        let Network::ThisMachine { cas, .. } = network else {
            panic!("{network:?}");
        };
        let certs = certs::parse(&cas).expect("PEM");
        let mut certs: Vec<_> = certs.iter().map(|cert| cert.to_vec()).collect();
        certs.sort();
        certs
    }

    /// heph replaces the variable that names this file. So without the file, a
    /// target in a container would no longer trust the CAs that its image added.
    async fn the_file_that_the_containers_own_variable_names_is_added(way: Way) {
        let docker = FakeDocker::new("__never__");
        let image = "x@sha256:abc";
        docker.put(image, DEBIAN, CA_1);
        let corp = docker.put(image, "/opt/corp.pem", CA_2);
        let der = [0x30, 0x03, 0x30, 0x01, 0x03];
        let other = docker.put(image, "/opt/other cas.der", der);
        docker.env(image, MAIN_CA_VAR, &corp);
        let [first, second, third] = [1, 2, 3].map(|n| vec![0x30, 0x03, 0x30, 0x01, n]);
        let asked = Asked::new(way, None);
        let cas = cas_in(asked.network(docker.config()).await);
        assert_eq!(cas, [first.clone(), second.clone()]);
        assert_eq!(docker.count("cp"), 2, "{:?}", docker.calls());

        let mut config = docker.config();
        config["run_args"] = serde_json::json!(["-e", format!("{MAIN_CA_VAR}={other}")]);
        let cas = cas_in(asked.network(config).await);
        assert_eq!(cas, [first.clone(), third], "`run_args` win over the image");

        docker.on(
            "cp",
            "case \"$3\" in *corp.pem) echo no daemon >&2; exit 1 ;; esac",
        );
        // `docker cp` does not see a file on a `tmpfs`, but the container does. The
        // container reads the file itself, and not the archive that `docker cp` writes.
        std::fs::write(&corp, CA_2).expect("write");
        let asked = Asked::new(way, None);
        let cas = cas_in(asked.network(docker.config()).await);
        assert_eq!(cas, [first, second]);

        docker.on("exec", "[ \"$3\" != cat ] || exit 1");
        let asked = Asked::new(way, None);
        let ctoken = Arc::new(hcore::hasync::StdCancellationToken::new());
        let failed = asked.spawn(docker.config(), false, &ctoken).await;
        let e = failed.expect("network panicked").expect_err("no copy");
        assert!(format!("{e:#}").contains("no daemon"), "{e:#}");
    }

    /// What `done` gives, and its warnings on this thread, one per line.
    async fn with_warnings<T>(done: impl Future<Output = T>) -> (T, String) {
        use std::io::{Read as _, Seek as _};
        let mut log = tempfile::tempfile().expect("a file");
        let writer = log.try_clone().expect("the same file");
        // With a second subscriber, tracing does not ask only the first one that
        // saw a callsite.
        let _second = hcore::blocking::set_default(&tracing_subscriber::registry().into());
        let guard = hcore::blocking::set_default(
            &tracing_subscriber::fmt()
                .with_writer(Mutex::new(writer))
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish()
                .into(),
        );
        let done = done.await;
        drop(guard);
        let mut text = String::new();
        log.rewind().expect("the file's start");
        log.read_to_string(&mut text).expect("its text");
        (done, text)
    }

    /// heph replaces such a value too, so the user has to know which CAs are
    /// missing. The CAs of the image must still reach the targets.
    #[tokio::test]
    async fn a_variable_that_names_no_ca_list_gives_one_warning() {
        let image = "x@sha256:abc";
        for (path, why) in [
            ("/opt/text.pem", Some("no certificate")),
            ("/no/such=file.pem", Some("finds no file")),
            ("certs/relative.pem", Some("relative")),
            ("", None),
        ] {
            let docker = FakeDocker::new("__never__");
            docker.put(image, DEBIAN, CA_1);
            let path = match path {
                "/opt/text.pem" => docker.put(image, path, "no certificate\n"),
                _ => path.to_string(),
            };
            docker.env(image, MAIN_CA_VAR, &path);
            let asked = Asked::new(|runner| (runner, None), None);
            let twice = async {
                asked.network(docker.config()).await;
                asked.network(docker.config()).await
            };
            let (network, warnings) = with_warnings(twice).await;
            assert_eq!(network, Network::this_machine(CA_1.into()), "{path}");
            let expected = usize::from(why.is_some());
            assert_eq!(warnings.lines().count(), expected, "{path}: {warnings}");
            if let Some(why) = why {
                for says in [MAIN_CA_VAR, &path, why] {
                    assert!(warnings.contains(says), "{says}: {warnings}");
                }
            }
        }
    }

    /// A container with other `run_args` can have another file over the bundle of
    /// the image, so it does not get what was read for the first one.
    async fn a_bundle_is_read_once_for_the_same_files(way: Way) {
        let docker = FakeDocker::new("__never__");
        docker.put("x@sha256:abc", DEBIAN, CA_1);
        let asked = Asked::new(way, None);
        for _ in 0..2 {
            let network = asked.network(docker.config()).await;
            assert_eq!(network, Network::this_machine(CA_1.into()));
        }
        assert_eq!(docker.count("cp"), 1);

        docker.put("x@sha256:abc", DEBIAN, CA_2);
        let mut config = docker.config();
        config["run_args"] = serde_json::json!(["-v", "/corp.pem:/etc/ssl/certs/ca.crt"]);
        let network = asked.network(config).await;
        assert_eq!(network, Network::this_machine(CA_2.into()));
    }

    /// `heph inspect network` starts the runner only to ask for its network. For a
    /// daemon on another machine, the endpoint is the whole answer, so a container
    /// there would cost a pull for nothing.
    async fn the_start_starts_nothing_on_another_machine(way: Way) {
        let docker = FakeDocker::new("__never__");
        let asked = Asked::new(way, Some("ssh://far"));
        let ctoken = Arc::new(hcore::hasync::StdCancellationToken::new());
        let network = asked.spawn(docker.config(), true, &ctoken).await;
        let network = network.expect("network panicked").expect("network");
        assert_eq!(network, Network::OtherMachine);
        assert_eq!(docker.calls(), [""; 0]);

        // A target needs its container there too.
        let home = asked.home.path().to_str().expect("UTF-8");
        let entered = spawn_prepare_seeing(&[home], &asked.runner, docker.config(), &ctoken);
        entered.await.expect("prepare panicked").expect("prepare");
        assert_eq!(docker.count("run"), 1);
    }

    /// heph calls `start` for each target, outside the time limit of `network`. The
    /// target then enters the same container. A failure says why, as from
    /// `prepare`.
    async fn the_start_is_shared_and_reports_its_failure(way: Way) {
        let docker = FakeDocker::new("__never__");
        let asked = Asked::new(way, None);
        let ctoken = Arc::new(hcore::hasync::StdCancellationToken::new());
        let all = (0..3).map(|_| asked.spawn(docker.config(), true, &ctoken));
        for network in futures::future::join_all(all).await {
            network.expect("network panicked").expect("network");
        }
        let home = asked.home.path().to_str().expect("UTF-8");
        let entered = spawn_prepare_seeing(&[home], &asked.runner, docker.config(), &ctoken);
        entered.await.expect("prepare panicked").expect("prepare");
        assert_eq!(docker.count("run"), 1, "{:?}", docker.calls());

        let docker = FakeDocker::new("__never__");
        docker.on("run", "echo no space >&2; exit 125");
        let started = asked.spawn(docker.config(), true, &ctoken).await;
        let entered = spawn_prepare_seeing(&[home], &asked.runner, docker.config(), &ctoken);
        let started = started.expect("start panicked").map(drop);
        let entered = entered.await.expect("prepare panicked").map(drop);
        for failed in [started, entered] {
            let e = format!("{:#}", failed.expect_err("no container"));
            let says = "run` failed for image x@sha256:abc: no space";
            assert!(e.contains(says), "{e}");
        }
    }
}
