//! The builtin `session` runner: hold an environment open, run targets in it.
//!
//! Its config is the argv that runs a command *inside* the environment, plus
//! the environment that argv itself is started with:
//!
//! ```json
//! { "runner": "session",
//!   "config": { "launch": ["devenv", "shell", "--"],
//!               "launch_env": {"PATH": "…"}, "cwd": "/repo" } }
//! ```
//!
//! The runner appends `heph __runner-agent --socket S` to that, so the agent
//! runs inside whatever `launch` sets up. Everything after is the protocol in
//! [`crate::agent`].
//!
//! # The launch starts from nothing
//!
//! The launch command runs under `env_clear` plus the config's `launch_env`,
//! in the config's `cwd` (or `/`; a relative one is taken from the workspace
//! root), never with heph's own environment or working directory. A launch like
//! `devenv shell --` passes what it was started with through to the agent, and
//! the agent's environment is every target's base. If the launch inherited
//! heph's environment, each target would get whatever the user exported in the
//! shell that ran heph, and none of it would be in any key. Two machines that
//! differ only in an exported `GOFLAGS` would then share one artifact.
//! `launch_env` lives in `runner.json`, so the runner target's hashout covers it.
//!
//! # The environment is the agent's, not a declaration
//!
//! Nothing here says what the environment *contains*. The agent is a process
//! that the launch put inside the environment, so its own `environ` **is** the
//! environment. Targets are built from it (see [`crate::agent`]) rather than
//! from a map that somebody has to copy into `runner.json`.
//!
//! That is sound for the cache because a consumer names the runner *target*,
//! whose hashout is one of its hashed inputs. So whatever the runner provides
//! is already in the consumer's cache key. A declared copy would be a second
//! thing to keep in sync with the first, and the two could drift apart.
//!
//! So **a plugin that only wants agent mode needs no runner code at all.** It
//! writes a `runner.json` naming `session` with the right `launch` prefix. The
//! descriptor passing, the cancellation, the signal handling and the session
//! pooling are shared. A plugin only writes its own runner when it has a
//! lifecycle of its own to manage: the OCI plugin does, the devenv one does
//! not.

use crate::SpecRewrite;
use crate::agent::{AGENT_SUBCOMMAND, CLIENT_SUBCOMMAND, PLAN_FLAG, SOCK_ENV};
use crate::machine::handoff::{Files, Handoff};
use crate::machine::settings::Machine;
use crate::opened::{self, Check, DropFolder, Plan, RecordedEnv};
use crate::registry::{ExecRunner, HostRoute, Network, OnThisHost, RunnerCtx};
use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::hash::RandomState;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long to wait for a freshly-launched agent to answer.
///
/// It is long because a cold `devenv shell` evaluates nix, which takes minutes
/// on an empty store. It only stops a launch command that will never answer. A
/// user's Ctrl-C does not wait for it: that arrives through the cancellation
/// token.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(600);

/// How much of the launch command's output to keep for a failure message.
/// A tail, because the useful part of a nix or docker failure is the end.
const LAUNCH_TAIL_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SessionConfig {
    /// argv that runs a command inside the environment. The agent invocation is
    /// appended to it.
    pub launch: Vec<String>,
    /// Working directory for the *launch* command, not for targets, which get
    /// their own sandbox cwd from the request. `devenv shell` resolves its
    /// environment relative to where it runs, so a runner target that is not in
    /// the devenv root has to say where the root is.
    ///
    /// Absolute, or relative to the workspace root, which it may not leave: a
    /// `runner.json` with a relative one names no machine's path.
    ///
    /// Unset means `/`, never the directory heph was invoked from. Otherwise
    /// the environment the launch enters would depend on the user's working
    /// directory, which is in no key.
    #[serde(default)]
    pub cwd: Option<String>,
    /// The *launch* command's whole environment, over `env_clear`.
    ///
    /// Not the targets' environment, which is whatever the launch then puts the
    /// agent inside. This is what the launch needs to get there (`PATH` to find
    /// `devenv`, `HOME` for nix's settings). **Hashed**: it lives in
    /// `runner.json`, so the runner target's hashout, and through it every
    /// consumer's key, covers it. The launch gets nothing else of heph's own
    /// environment, except [`launch_pass_env`](Self::launch_pass_env) and the CA
    /// variables.
    #[serde(default)]
    pub launch_env: BTreeMap<String, String>,
    /// Variables that the launch command gets from the host, unless `launch_env`
    /// declares them. Only the names are in a key.
    ///
    /// Targets do not get them: the agent removes each one that still has the
    /// host's value. It cannot do that if the environment changed the value, for
    /// example by adding to `PATH`. [`recorded_env`](Self::recorded_env) finds
    /// such a change.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub launch_pass_env: BTreeSet<String>,
    /// Variables that targets get with their exact value, also if it names one of
    /// [`drop_folders`](Self::drop_folders). Needs
    /// [`recorded_env`](Self::recorded_env), which has the hash of that value, so
    /// the value is in the key and is compared.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub declared_pass_env: BTreeSet<String>,
    /// Variables that targets get from the host if the environment does not set
    /// them. Only the names are in a key, also if the environment sets a value.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub runtime_pass_env: BTreeSet<String>,
    /// Variables to drop from the opened environment. Needs
    /// [`recorded_env`](Self::recorded_env).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub drop_env: BTreeSet<String>,
    /// A variable whose value names one of these folders is dropped. Needs
    /// [`recorded_env`](Self::recorded_env).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub drop_folders: BTreeSet<DropFolder>,
    /// The environment that the runner target recorded. If the opened one
    /// differs, no target runs. With it, targets get the environment that
    /// [`crate::normalize`] returns.
    ///
    /// Record it without the CAs of the machine. The CA variables of heph are not
    /// compared, so the session opens the same with any CA and with none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_env: Option<RecordedEnv>,
}

impl SessionConfig {
    /// The host's variables that the launch command gets as they are.
    fn passed_to_launch(
        &self,
        host: impl Fn(&str) -> Option<OsString>,
    ) -> Vec<(OsString, OsString)> {
        self.launch_pass_env
            .iter()
            .filter(|name| !self.launch_env.contains_key(*name))
            .filter_map(|name| Some((name.into(), host(name)?)))
            .collect()
    }
}

/// A live agent.
struct Session {
    socket: PathBuf,
    /// The write end of the agent's stdin, held open for the session's life.
    ///
    /// It tells the agent that heph is gone, and it is the only teardown that
    /// always works. The OS closes descriptors at process exit whether or not
    /// destructors run, so the agent sees EOF and exits even when heph panics,
    /// calls `process::exit`, or is `SIGKILL`ed. `shutdown` is the normal
    /// teardown, but it can be skipped.
    _keepalive: Option<std::process::ChildStdin>,
    pgid: i32,
    /// The variables of the agent's environment that can name a CA file. Empty
    /// if heph had nothing to add when the session started. `None` if the agent
    /// did not say, for example because it cannot see heph's bundle.
    env: Option<Vec<(OsString, OsString)>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.pgid > 0 {
            // SAFETY: a pgid this process created via `setsid`.
            unsafe { libc::killpg(self.pgid, libc::SIGTERM) };
        }
        _ = std::fs::remove_file(&self.socket);
    }
}

/// Sessions, keyed by `(runner address, fingerprint)`.
///
/// Not the fingerprint alone. It is author-supplied in a hand-written runner,
/// so two unrelated runners that declare the same string would share one
/// environment. The second one's targets would then run somewhere the build
/// never described.
type SessionKey = (String, String);

/// One lazily-started session, behind a per-key async lock.
type SessionSlot = Arc<tokio::sync::Mutex<Option<Arc<Session>>>>;

/// A started agent, remembered for teardown.
///
/// Kept separately from `slots` because teardown runs from `Drop`, which cannot
/// await the per-key async lock a slot sits behind. A plain list of pgids is
/// all the killpg needs and it can be taken synchronously.
///
/// Listed only while the agent is not reaped, so the number is always its own.
#[derive(Debug, Clone)]
struct Live {
    pgid: i32,
    socket: PathBuf,
}

pub struct SessionRunner {
    /// Where a relative [`SessionConfig::cwd`] is taken from.
    workspace_root: PathBuf,
    /// The directory under which this user's private socket directory is
    /// made: [`SOCKET_ROOT`] outside tests. See [`socket_path`].
    socket_root: PathBuf,
    /// One slot per key. Two targets that need the same new session at once
    /// start one agent rather than two, while two *different* sessions still
    /// start concurrently.
    ///
    /// The slot holds `None` after a failed start rather than a cached error. A
    /// transient failure (a network error during nix evaluation) must not fail
    /// every remaining target in the process.
    slots: Mutex<HashMap<SessionKey, SessionSlot>>,
    /// Every agent this runner has started, for [`ExecRunner::shutdown`].
    live: Mutex<Vec<Live>>,
    /// Gives the launch this machine's CAs.
    machine: Option<Arc<Machine>>,
}

impl SessionRunner {
    /// The runner of the workspace at `workspace_root`, which is absolute.
    /// Sockets go under [`SOCKET_ROOT`].
    pub fn new(workspace_root: PathBuf) -> Self {
        Self::with_socket_root(workspace_root, PathBuf::from(SOCKET_ROOT))
    }

    /// Sockets go under `socket_root` instead, so a test does not share the
    /// real per-user directory with every other heph on the machine.
    pub fn with_socket_root(workspace_root: PathBuf, socket_root: PathBuf) -> Self {
        Self {
            workspace_root,
            socket_root,
            slots: Mutex::new(HashMap::new()),
            live: Mutex::new(Vec::new()),
            machine: None,
        }
    }

    /// Give the launch commands the CAs of `machine`, so that an environment tool can
    /// download behind an interceptor. The runner can then also say which CAs its
    /// sessions have.
    pub fn with_machine(mut self, machine: Arc<Machine>) -> Self {
        self.machine = Some(machine);
        self
    }

    fn slot(
        &self,
        key: SessionKey,
    ) -> anyhow::Result<Arc<tokio::sync::Mutex<Option<Arc<Session>>>>> {
        let mut slots = self
            .slots
            .lock()
            .map_err(|_poisoned| anyhow::anyhow!("exec-runner session table poisoned"))?;
        Ok(Arc::clone(slots.entry(key).or_default()))
    }

    async fn session(
        &self,
        ctx: &RunnerCtx<'_>,
        cfg: &SessionConfig,
    ) -> anyhow::Result<Arc<Session>> {
        let key = (ctx.addr.to_string(), ctx.fingerprint.to_string());
        let slot = self.slot(key)?;
        let mut guard = slot.lock().await;
        if let Some(live) = guard.as_ref() {
            return Ok(Arc::clone(live));
        }
        let started = Arc::new(self.launch(ctx, cfg).await?);
        *guard = Some(Arc::clone(&started));
        Ok(started)
    }

    async fn launch(&self, ctx: &RunnerCtx<'_>, cfg: &SessionConfig) -> anyhow::Result<Session> {
        if cfg.launch.is_empty() {
            anyhow::bail!(
                "runner {}: the `session` runner needs a `launch` argv — the command that runs \
                 something inside the environment, e.g. [\"devenv\", \"shell\", \"--\"]",
                ctx.addr
            );
        }
        let cwd = launch_dir(&self.workspace_root, cfg.cwd.as_deref())
            .with_context(|| format!("runner {}", ctx.addr))?;

        let exe = std::env::current_exe()
            .map_err(|e| anyhow::anyhow!("runner {}: locate the heph binary: {e}", ctx.addr))?;

        // Short, for `sun_path`. No two launches share a name. Otherwise the end
        // of one deletes the files of the other. Two containers can share the
        // folder and have equal process numbers, so the last part is random.
        let random = std::hash::BuildHasher::hash_one(&RandomState::new(), 0_u8);
        let stem = format!("{}-{}-{random:016x}", short_digest(ctx), std::process::id());
        let socket = socket_path(&self.socket_root, &format!("{stem}.sock"))
            .with_context(|| format!("runner {}: place the agent socket", ctx.addr))?;
        if let Some(dir) = socket.parent() {
            // No launch lasts longer, so none needs an older file.
            opened::delete_files_of_the_dead(dir, HANDSHAKE_TIMEOUT);
        }

        let mut env: BTreeMap<OsString, OsString> = cfg
            .launch_env
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect();
        let launch_only = cfg.passed_to_launch(|name| std::env::var_os(name));
        env.extend(launch_only.iter().cloned());

        let files = Files::beside(&socket);
        let handoff = tokio::select! {
            biased;
            () = ctx.ctoken.cancelled() => anyhow::bail!(
                "runner {}: cancelled while starting the session agent",
                ctx.addr
            ),
            handoff = self.handoff(&env) => handoff,
        };
        let nothing_to_add = handoff.is_none();
        let handoff = handoff.map(|mut handoff| {
            for (name, was) in &mut handoff.was {
                // Targets do not get a value that only the launch has from the host.
                if launch_only
                    .iter()
                    .any(|(launch_only, _)| launch_only == name)
                {
                    *was = None;
                }
            }
            handoff
        });
        let handoff = handoff.filter(|handoff| {
            let handed = files.hand_over(handoff);
            if let Err(e) = &handed {
                tracing::warn!(
                    runner = ctx.addr,
                    error = %format!("{e:#}"),
                    "the session runs without the CAs added to this machine"
                );
            }
            handed.is_ok()
        });
        if let Some(Handoff { bundle, was }) = &handoff {
            env.extend(was.iter().map(|(name, _)| (name.clone(), bundle.into())));
        }

        let opened = opened::Files::beside(&socket);
        let plan = self
            .plan(cfg, &cwd, launch_only, handoff.as_ref())
            .with_context(|| format!("runner {}", ctx.addr))?;
        if let Some(plan) = &plan {
            opened
                .hand_over(plan)
                .with_context(|| format!("runner {}", ctx.addr))?;
        }
        let (program, args) = build_launch_argv(cfg, &exe, &socket, plan.is_some())
            .with_context(|| format!("runner {}", ctx.addr))?;

        // `std::process::Command`, not `proc_exec`, which would deadlock on
        // exit.
        //
        // `proc_exec`'s only public wait is `spawn_wait`, which parks a blocking
        // task for the child's whole life. A session agent outlives every
        // request, so that task never completes. tokio's runtime shutdown
        // *joins* blocking threads, so the runtime would wait for the agent
        // while the agent waits to be killed by teardown. Another order does
        // not fix it: by the time the runtime is shutting down, `Engine::drop`
        // has already run.
        //
        // `has_exited` is non-blocking and needs no thread at all.
        let mut cmd = launch_command(&env, &cwd, &program, &args, &socket);
        cmd
            // Piped, and never inherited. An inherited descriptor makes the
            // agent a co-owner of heph's own stdout and stderr, and the agent
            // outlives the request that started it. Anything that reads heph's
            // output to EOF would then wait on the *agent*, forever and with
            // no error.
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Tells the agent that heph is gone. heph holds the write end; the
            // agent reads it and exits on EOF. The OS closes descriptors at
            // process exit whether or not destructors run. So this works after
            // a panic, a `process::exit` and a `SIGKILL`, which no teardown
            // hook would see.
            .stdin(std::process::Stdio::piped());
        hproc::descriptors::pass_only_stdio(&mut cmd);

        use std::os::unix::process::CommandExt as _;
        // Its own session, so one target's cancellation cannot reach another's
        // and the agent's killpg reaches its whole tree. Declared outside the
        // `unsafe` below so each block holds exactly one unsafe operation.
        let new_session = || {
            // SAFETY: async-signal-safe, and the only call in the post-fork
            // window.
            if unsafe { libc::setsid() } == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        };
        // SAFETY: `pre_exec`'s contract is that the closure be
        // async-signal-safe. This one is a single `setsid`: no allocation, no
        // locks, nothing that can deadlock against a lock held across the fork.
        unsafe { cmd.pre_exec(new_session) };

        let mut child = cmd.spawn().map_err(|e| {
            // Names only: a value can be a credential (a proxy URL).
            let keys: Vec<&str> = cfg.launch_env.keys().map(String::as_str).collect();
            anyhow::anyhow!(
                "runner {}: start the session agent via {:?}: {e}\n\
                 hint: the launch runs with only the runner's `launch_env` ({keys:?}) and \
                 `launch_pass_env` ({:?}), not the rest of heph's environment",
                ctx.addr,
                cfg.launch,
                cfg.launch_pass_env,
            )
        })?;
        let pgid = child.id() as i32;
        let keepalive = child.stdin.take();

        // Drained continuously, not just on failure. An agent that fills the
        // pipe blocks in `write(2)`, so reading only on failure would deadlock
        // an environment that prints a lot at startup. The tail is bounded,
        // because this is a diagnostic and not a log.
        let tail = Arc::new(Mutex::new(String::new()));
        for stream in [
            child.stdout.take().map(TailSource::Out),
            child.stderr.take().map(TailSource::Err),
        ]
        .into_iter()
        .flatten()
        {
            let tail = Arc::clone(&tail);
            std::thread::spawn(move || stream.drain_into(&tail));
        }

        if let Ok(mut live) = self.live.lock() {
            live.push(Live {
                pgid,
                socket: socket.clone(),
            });
        }

        let mut starting = Starting {
            runner: self,
            socket: &socket,
            child: Some(child),
        };
        await_socket(&socket, &opened, pgid, &tail, ctx).await?;
        // An agent that does not know the plan serves without checking anything.
        anyhow::ensure!(
            plan.is_none() || opened.was_applied(),
            "runner {}: the session agent did not check its environment. It may be another \
             version of heph",
            ctx.addr
        );

        // `child` is dropped without a wait, which reaps nothing: the agent's
        // number stays its own, exited or not, for as long as heph runs. That
        // is what lets `shutdown` and `Session`'s drop signal it.
        starting.child = None;
        drop(starting);

        // The agent writes its answer before it opens the socket. The session
        // works without an answer.
        let env = handoff.and_then(|_| {
            let answer = files.answer().inspect_err(|e| {
                tracing::warn!(
                    runner = ctx.addr,
                    error = %format!("{e:#}"),
                    "the session agent did not say which CAs it has; its targets run without \
                     those added to this machine"
                );
            });
            answer.ok()
        });
        // heph had nothing to add, so it did not ask the agent. The agent is a
        // process on this machine all the same. The CA files that its environment
        // names stay unknown, and heph would change nothing with them.
        let env = if nothing_to_add {
            Some(Vec::new())
        } else {
            env
        };
        Ok(Session {
            socket,
            _keepalive: keepalive,
            pgid,
            env,
        })
    }

    /// The CAs of this machine for the launch, or `None` if there is nothing to
    /// add.
    async fn handoff(&self, env: &BTreeMap<OsString, OsString>) -> Option<Handoff> {
        self.machine.as_ref()?.launch(env).await
    }

    /// What the agent does with the environment that it opens. `None` if `cfg`
    /// asks for nothing.
    fn plan(
        &self,
        cfg: &SessionConfig,
        cwd: &Path,
        launch_only: Vec<(OsString, OsString)>,
        handoff: Option<&Handoff>,
    ) -> anyhow::Result<Option<Plan>> {
        for (field, empty) in [
            ("declared_pass_env", cfg.declared_pass_env.is_empty()),
            ("drop_env", cfg.drop_env.is_empty()),
            ("drop_folders", cfg.drop_folders.is_empty()),
        ] {
            anyhow::ensure!(
                empty || cfg.recorded_env.is_some(),
                "the session's `{field}` has an effect only with `recorded_env`"
            );
        }
        let asks = cfg.recorded_env.is_some()
            || !(cfg.launch_pass_env.is_empty() && cfg.runtime_pass_env.is_empty());
        if !asks {
            return Ok(None);
        }

        // Without a variable, the handoff names heph's home and not a bundle.
        let given_ca: Option<OsString> = handoff
            .filter(|handoff| !handoff.was.is_empty())
            .map(|handoff| handoff.bundle.clone().into());

        let check = cfg.recorded_env.clone().map(|recorded| {
            let machine = self.machine.as_ref();
            let mut folders: Vec<OsString> = machine.map(|s| s.dir().into()).into_iter().collect();
            let mut folders_of = Vec::new();
            for folder in &cfg.drop_folders {
                match folder {
                    DropFolder::Project => {
                        folders.extend([self.workspace_root.clone().into(), cwd.into()]);
                    }
                    DropFolder::HephHome => {
                        let home = machine.and_then(|machine| machine.dir().parent());
                        folders.extend(home.map(OsString::from));
                    }
                    DropFolder::Home => {
                        folders.extend(std::env::home_dir().map(OsString::from));
                    }
                    DropFolder::Temp => folders.push(std::env::temp_dir().into()),
                    DropFolder::ValueOf(name) => folders_of.push(name.clone()),
                }
            }
            Check {
                recorded,
                drop: cfg.drop_env.clone(),
                exact: cfg.declared_pass_env.clone(),
                ca_vars: machine
                    .map(|machine| machine.vars().clone())
                    .unwrap_or_default()
                    .iter()
                    .map(str::to_string)
                    .collect(),
                folders,
                folders_of,
            }
        });
        Ok(Some(Plan {
            launch_only,
            given_ca,
            unkeyed: cfg.runtime_pass_env.clone(),
            fill: cfg
                .runtime_pass_env
                .iter()
                .filter_map(|name| Some((name.into(), std::env::var_os(name)?)))
                .collect(),
            check,
        }))
    }

    /// Reap a half-started environment rather than leaving it behind for the
    /// rest of the process's life.
    ///
    /// The wait comes last: it frees the number, and the system may give it to
    /// anybody. So the group is killed before it, and the number is taken off
    /// `live` before it, whose lock a `shutdown` that is signalling it holds.
    fn end_failed_launch(&self, mut child: std::process::Child, socket: &Path) {
        let pgid = child.id() as i32;
        // An error means that it is no child of ours to signal any more.
        if has_exited(pgid).is_ok() {
            // SAFETY: a pgid this process created via `setsid`, whose leader
            // is not reaped.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|l| l.pgid != pgid);
        _ = std::fs::remove_file(socket);
        _ = child.wait();
    }
}

/// A launch whose agent has not answered yet. A drop ends the launch: it failed,
/// or nobody waits for it any more.
struct Starting<'a> {
    runner: &'a SessionRunner,
    socket: &'a Path,
    /// `None` once the agent has answered.
    child: Option<std::process::Child>,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            self.runner.end_failed_launch(child, self.socket);
        }
    }
}

/// One of the agent's output streams, drained into the shared tail.
enum TailSource {
    Out(std::process::ChildStdout),
    Err(std::process::ChildStderr),
}

impl TailSource {
    fn drain_into(self, tail: &Arc<Mutex<String>>) {
        use std::io::Read as _;
        let mut reader: Box<dyn std::io::Read> = match self {
            TailSource::Out(o) => Box::new(o),
            TailSource::Err(e) => Box::new(e),
        };
        let mut chunk = [0u8; 4096];
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 {
                return;
            }
            let Ok(mut buf) = tail.lock() else { return };
            let Some(fresh) = chunk.get(..n) else { return };
            buf.push_str(&String::from_utf8_lossy(fresh));
            if buf.len() > LAUNCH_TAIL_BYTES {
                let cut = buf.len() - LAUNCH_TAIL_BYTES;
                // Trim on a char boundary; a split UTF-8 sequence would panic
                // the drain and lose the rest of the output.
                let cut = (cut..buf.len())
                    .find(|i| buf.is_char_boundary(*i))
                    .unwrap_or(buf.len());
                buf.replace_range(..cut, "");
            }
        }
    }
}

/// `<launch...> <heph> __runner-agent --socket <path>`, and [`PLAN_FLAG`] if heph
/// wrote a plan for the agent.
fn build_launch_argv(
    cfg: &SessionConfig,
    exe: &Path,
    socket: &Path,
    has_plan: bool,
) -> anyhow::Result<(PathBuf, Vec<OsString>)> {
    let mut it = cfg.launch.iter();
    let head = it
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty `launch` argv"))?;
    // Refused here rather than left to `execvp`, which would search libc's
    // default path. It would report a bare `No such file or directory` for a
    // program that is on the user's `PATH`, and so blame the tool instead of
    // the missing `PATH`.
    let has_path = cfg.launch_env.contains_key("PATH") || cfg.launch_pass_env.contains("PATH");
    if !head.contains('/') && !has_path {
        anyhow::bail!(
            "the `launch` program {head:?} is a bare name, but `launch_env` declares no PATH to \
             find it on. The launch starts from an empty environment, not heph's: add \"PATH\" \
             to `launch_env` or to `launch_pass_env`, or give `launch` an absolute path"
        );
    }
    let mut args: Vec<OsString> = it.map(OsString::from).collect();
    args.push(exe.as_os_str().to_os_string());
    args.push(OsString::from(AGENT_SUBCOMMAND));
    args.push(OsString::from("--socket"));
    args.push(socket.as_os_str().to_os_string());
    args.extend(has_plan.then(|| PLAN_FLAG.into()));
    Ok((PathBuf::from(head), args))
}

/// Where the launch runs: `cwd` if it is absolute, inside `workspace_root` if
/// it is relative, and `/` without one.
///
/// A relative `cwd` that climbs out of the workspace is refused: what lies
/// there is another thing on every machine. `..` is taken out of the text, so
/// that a link on the way cannot lead it out either.
fn launch_dir(workspace_root: &Path, cwd: Option<&str>) -> anyhow::Result<PathBuf> {
    use std::path::Component;

    let cwd = Path::new(cwd.unwrap_or("/"));
    if cwd.is_absolute() {
        return Ok(cwd.to_path_buf());
    }
    let mut inside = PathBuf::new();
    for part in cwd.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => anyhow::ensure!(
                inside.pop(),
                "the session's `cwd` {cwd:?} leaves the workspace. A relative `cwd` is taken \
                 from the workspace root: give a directory inside it, or an absolute path"
            ),
            part => inside.push(part),
        }
    }
    Ok(workspace_root.join(inside))
}

/// The launch `Command`'s argv, cwd and environment.
///
/// The environment is `env`: what the config declares, and CA variables that the
/// agent undoes. [`SOCK_ENV`] comes last, so a config cannot point the agent at
/// another socket. `cwd` is [`launch_dir`]'s. Nothing else of heph's own
/// environment or working directory gets through: the module docs say why that
/// would be a cache leak.
fn launch_command(
    env: &BTreeMap<OsString, OsString>,
    cwd: &Path,
    program: &Path,
    args: &[OsString],
    socket: &Path,
) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .env(SOCK_ENV, socket);
    cmd
}

/// A short, stable name for this runner's socket.
fn short_digest(ctx: &RunnerCtx<'_>) -> String {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = xxhash_rust::xxh3::Xxh3Default::new();
    ctx.addr.hash(&mut h);
    ctx.fingerprint.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// The launch command's captured output, for a diagnostic.
fn launch_output(tail: &Arc<Mutex<String>>) -> String {
    match tail.lock() {
        Ok(buf) if buf.trim().is_empty() => "(it printed nothing)".to_string(),
        Ok(buf) => format!("\n{}", buf.trim_end()),
        Err(_poisoned) => "(unavailable)".to_string(),
    }
}

/// The launch argv, for a diagnostic. It is read from the config again rather
/// than passed down, since this path only runs on an error.
fn cfg_launch_hint(ctx: &RunnerCtx<'_>) -> Vec<String> {
    SessionConfig::deserialize(ctx.config)
        .map(|c| c.launch)
        .unwrap_or_default()
}

/// Where agent sockets go.
///
/// Not heph's home: its depth depends on where the user keeps the repository.
/// `sun_path` is 104 bytes on macOS (108 on Linux), and a nested worktree is
/// enough to overflow it. Not `$TMPDIR` either: a macOS one is
/// `/var/folders/xy/<~30 chars>/T/`, which uses most of those bytes, and it is
/// absent in a plugin's environment. A literal `/tmp` is short, present, and
/// the same on every supported platform.
///
/// It is shared, so sockets go in a per-user subdirectory that
/// [`ensure_private_dir`] vets: a directory someone else pre-created there
/// would otherwise hand them the socket every target's stdio is passed through.
///
/// The credential helper's per-consumer sockets go here too, through
/// [`private_socket_path`], for the same reasons.
pub const SOCKET_ROOT: &str = "/tmp";

/// macOS `sun_path` is 104 bytes, Linux 108. The smaller is the limit
/// everywhere, so the behavior is the same on both.
pub const SUN_PATH_MIN: usize = 104;

/// The socket named `name`, in this user's private (`0700`) directory under
/// `root`, which is [`SOCKET_ROOT`] outside tests. The directory is created if
/// missing and vetted if not. A path that would not fit `sun_path` on every
/// supported platform is refused, naming the limit, and never truncated.
pub fn private_socket_path(root: &Path, name: &str) -> anyhow::Result<PathBuf> {
    socket_path(root, name)
}

/// The socket named `name`, in this user's private directory under `root`.
fn socket_path(root: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let dir = root.join(format!("heph-{}", rustix::process::geteuid().as_raw()));
    let socket = dir.join(name);
    if !fits_sun_path(&socket) {
        // Only reachable with a deep test root; the real one is `/tmp`.
        anyhow::bail!(
            "socket path is {} bytes, over the {SUN_PATH_MIN}-byte unix-socket limit: \
             {socket:?}",
            socket.as_os_str().len()
        );
    }
    ensure_private_dir(&dir)?;
    Ok(socket)
}

/// Checked rather than left to `bind`, which fails with `ENAMETOOLONG` or, on
/// some libcs, silently truncates the path so that two sessions share a socket.
fn fits_sun_path(socket: &Path) -> bool {
    socket.as_os_str().as_encoded_bytes().len() < SUN_PATH_MIN
}

/// Create `dir` as `0700`, or accept it only if it already is a real directory
/// owned by this user that no one else can enter.
///
/// It lives in a world-writable parent, so its existence proves nothing: it
/// could be another user's, or a symlink to one. `symlink_metadata` rather
/// than `metadata` for exactly that reason.
fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("create agent socket dir {dir:?}")),
    }
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("inspect agent socket dir {dir:?}"))?;
    let euid = rustix::process::geteuid().as_raw();
    if !meta.file_type().is_dir() || meta.uid() != euid || meta.mode() & 0o077 != 0 {
        anyhow::bail!(
            "agent socket dir {dir:?} is not a private directory of this user (want a directory \
             owned by uid {euid} with mode 0700; found {}, uid {}, mode {:o}). Remove it and \
             retry.",
            if meta.file_type().is_symlink() {
                "a symlink"
            } else if meta.file_type().is_dir() {
                "a directory"
            } else {
                "a file"
            },
            meta.uid(),
            meta.mode() & 0o7777,
        );
    }
    Ok(())
}

/// Whether the child `pid` has exited, without reaping it: its number, and that
/// of the group it leads, stay its own until it is waited for.
fn has_exited(pid: i32) -> rustix::io::Result<bool> {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let pid = Pid::from_raw(pid).ok_or(rustix::io::Errno::CHILD)?;
    let how = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    rustix::io::retry_on_intr(|| waitid(WaitId::Pid(pid), how)).map(|status| status.is_some())
}

/// Wait for the agent to start answering.
///
/// Polls rather than watching the directory, because it must also notice that
/// the launch command died. Cancellation is checked every tick: a user is most
/// likely to press Ctrl-C during a cold environment start, and a timeout alone
/// would ignore it for minutes.
async fn await_socket(
    socket: &Path,
    opened: &opened::Files,
    agent: i32,
    tail: &Arc<Mutex<String>>,
    ctx: &RunnerCtx<'_>,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        // Before the reason is read, so that an agent which gives one and exits
        // in between is not reported as one that failed to start.
        let exited = has_exited(agent).unwrap_or(true);
        // The launch command can outlive an agent that refused, so its exit does
        // not replace this.
        if let Some(why) = opened.refusal() {
            anyhow::bail!("runner {}: {why}", ctx.addr);
        }
        if ctx.ctoken.is_cancelled() {
            anyhow::bail!(
                "runner {}: cancelled while starting the session agent",
                ctx.addr
            );
        }
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            return Ok(());
        }
        // Without this check, an agent that cannot run in its container image
        // looks like a hung build until `HANDSHAKE_TIMEOUT`. The message
        // carries the end of the launch command's own output, from `tail`.
        //
        // Seen without reaping it: its number is on `live` for a `shutdown` to
        // signal, and `end_failed_launch` has yet to kill its group.
        if exited {
            anyhow::bail!(
                "runner {}: the session agent exited before it started listening.\n  launch: \
                 {:?}\n  output: {}\nA container runner most often fails here because the \
                 image cannot execute the heph binary — heph is mounted in from the host, so a \
                 macOS binary cannot run in a Linux image.",
                ctx.addr,
                cfg_launch_hint(ctx),
                launch_output(tail),
            );
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "runner {}: the session agent did not start within {}s.\n  launch: {:?}\n  \
                 output: {}",
                ctx.addr,
                HANDSHAKE_TIMEOUT.as_secs(),
                cfg_launch_hint(ctx),
                launch_output(tail),
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[async_trait::async_trait]
impl ExecRunner for SessionRunner {
    fn name(&self) -> &str {
        "session"
    }

    /// A signal and an unlink per agent; it waits for none of them to exit.
    fn shutdown_is_prompt(&self) -> bool {
        true
    }

    /// The environment is the agent's `environ`, which this process cannot see.
    /// The agent composes the final `PATH` from what the client forwards. A
    /// fallback added here would come ahead of the environment's own `PATH`.
    fn supplies_environment(&self) -> bool {
        true
    }

    /// The agent runs targets on the paths the driver computed, which the
    /// launched environment reaches at the same place: the target reads the
    /// presented files where heph renames them.
    fn pins_presented_files(&self) -> bool {
        false
    }

    /// The agent is a process on this host, and runs the target as one.
    fn host_route(&self) -> Option<&dyn HostRoute> {
        Some(&OnThisHost)
    }

    /// Kill every agent this runner started.
    ///
    /// The sessions are also behind `slots`, but teardown runs from `Drop` and
    /// cannot await the per-key async lock of a slot. A synchronous caller can
    /// take the flat `live` list.
    fn shutdown(&self) {
        let Ok(mut live) = self.live.lock() else {
            return;
        };
        for session in live.drain(..) {
            if session.pgid > 0 {
                // SAFETY: a pgid this process created via `setsid`.
                unsafe { libc::killpg(session.pgid, libc::SIGTERM) };
            }
            _ = std::fs::remove_file(&session.socket);
        }
    }

    async fn start(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<()> {
        self.session(ctx, &session_config(ctx)?).await.map(drop)
    }

    /// The agent is a process on this machine. A target gets the agent's
    /// environment, and its own variables replace those of the same name.
    async fn network(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
        let session = self.session(ctx, &session_config(ctx)?).await?;
        Ok(match &session.env {
            Some(env) => Network::ThisMachine {
                env: env.clone(),
                cas: Vec::new(),
            },
            None => Network::unknown(
                "the agent of the session did not say which CA files its environment names",
            ),
        })
    }

    async fn prepare(
        &self,
        ctx: &RunnerCtx<'_>,
        mut rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        let session = self.session(ctx, &session_config(ctx)?).await?;

        let exe = std::env::current_exe()
            .map_err(|e| anyhow::anyhow!("runner {}: locate the heph binary: {e}", ctx.addr))?;

        // The target's own program becomes an argument of the client, which is
        // what heph forks in its place. `program` moves because it is the path
        // `execve` resolves, not merely argv[0].
        let mut args: Vec<OsString> = Vec::with_capacity(rewrite.args.len() + 3);
        args.push(OsString::from(CLIENT_SUBCOMMAND));
        args.push(OsString::from("--"));
        args.push(rewrite.program.clone().into_os_string());
        args.append(&mut rewrite.args);
        rewrite.args = args;
        rewrite.program = exe;

        // The one control value that is passed in the environment. The agent
        // strips this exact key before `execve`.
        rewrite.env.retain(|(k, _)| k != SOCK_ENV);
        rewrite.env.push((
            OsString::from(SOCK_ENV),
            session.socket.clone().into_os_string(),
        ));
        Ok(rewrite)
    }
}

fn session_config(ctx: &RunnerCtx<'_>) -> anyhow::Result<SessionConfig> {
    SessionConfig::deserialize(ctx.config)
        .map_err(|e| anyhow::anyhow!("runner {}: parse session config: {e}", ctx.addr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::settings::MachineConfig;
    use crate::machine::variables::CaVars;
    use std::ffi::OsStr;

    /// A cancelled run drops the launch that it waits for. Without this, the
    /// launched process stays.
    #[tokio::test]
    async fn a_launch_that_nobody_waits_for_ends() {
        let root = tempfile::tempdir_in("/tmp").expect("tempdir");
        let up = root.path().join("up");
        let script = r#"echo $$ > "$UP.new"; /bin/mv "$UP.new" "$UP"; exec /bin/sleep 30"#;
        let cfg = SessionConfig {
            launch: ["/bin/sh", "-c", script].map(String::from).to_vec(),
            launch_env: BTreeMap::from([("UP".to_string(), up.display().to_string())]),
            ..SessionConfig::default()
        };
        let runner =
            SessionRunner::with_socket_root(root.path().to_path_buf(), root.path().to_path_buf());
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let ctx = RunnerCtx::new("//r:r", "fp", &serde_json::Value::Null, &ctoken);
        let started = async {
            while !up.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            res = runner.launch(&ctx, &cfg) => panic!("it has no socket: {:?}", res.err()),
            () = started => {}
        }
        let pid = std::fs::read_to_string(&up).expect("its pid");
        let pid = pid.trim().parse().expect("a pid");
        let gone = Err(rustix::io::Errno::CHILD);
        assert_eq!(has_exited(pid), gone, "heph did not reap the launch");
        assert!(runner.live.lock().expect("lock").is_empty());
    }

    #[test]
    fn launch_argv_appends_the_agent_invocation() {
        let cfg = SessionConfig {
            launch: vec!["devenv".to_string(), "shell".to_string(), "--".to_string()],
            launch_env: BTreeMap::from([("PATH".to_string(), "/bin".to_string())]),
            ..SessionConfig::default()
        };
        let argv = |has_plan| {
            let (exe, socket) = (Path::new("/usr/local/bin/heph"), Path::new("/run/x.sock"));
            build_launch_argv(&cfg, exe, socket, has_plan).expect("argv")
        };
        let last = argv(true).1.pop();
        assert_eq!(last, Some(PLAN_FLAG.into()), "the agent must miss its plan");
        let (program, args) = argv(false);
        assert_eq!(program, PathBuf::from("devenv"));
        assert_eq!(
            args,
            vec![
                OsString::from("shell"),
                OsString::from("--"),
                OsString::from("/usr/local/bin/heph"),
                OsString::from("__runner-agent"),
                OsString::from("--socket"),
                OsString::from("/run/x.sock"),
            ]
        );
    }

    #[test]
    fn sockets_go_in_a_private_per_user_dir() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::Builder::new()
            .prefix("hs")
            .tempdir_in("/tmp")
            .expect("tempdir");
        let socket = socket_path(root.path(), "ab12cd34-999.sock").expect("placed");

        assert!(fits_sun_path(&socket), "{socket:?}");
        let dir = socket.parent().expect("parent");
        assert_eq!(dir.parent(), Some(root.path()));
        let mode = std::fs::metadata(dir).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        // Reused, not refused, the second time.
        socket_path(root.path(), "ab12cd34-1000.sock").expect("reused");
    }

    /// Without this check, `bind` fails with `ENAMETOOLONG` or, on some libcs,
    /// silently truncates the path so that two sessions share a socket.
    #[test]
    fn an_overlong_socket_path_is_refused_with_the_limit() {
        let deep = PathBuf::from(format!("/nonexistent/{}", "x".repeat(120)));
        let err = socket_path(&deep, "ab12cd34-999.sock").expect_err("must refuse");
        assert!(format!("{err:#}").contains("104"), "{err:#}");
        assert!(!deep.exists(), "nothing is created for a refused path");
    }

    /// `/tmp` is shared: a directory anyone else can enter would let them at the
    /// socket every target's stdio passes through.
    #[test]
    fn a_short_socket_dir_others_can_enter_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("open");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let err = ensure_private_dir(&dir).expect_err("must refuse");
        assert!(format!("{err:#}").contains("mode 777"), "{err:#}");
    }

    #[test]
    fn a_symlinked_short_socket_dir_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let target = root.path().join("real");
        std::fs::create_dir(&target).expect("mkdir");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let err = ensure_private_dir(&link).expect_err("must refuse");
        assert!(format!("{err:#}").contains("a symlink"), "{err:#}");
    }

    #[test]
    fn an_empty_launch_argv_is_rejected() {
        let cfg = SessionConfig::default();
        build_launch_argv(&cfg, Path::new("/heph"), Path::new("/s.sock"), false)
            .expect_err("an empty launch argv has no command to run");
    }

    /// The launch sees the config's `launch_env` and the socket, and nothing of
    /// this process's environment. Otherwise targets would get variables of the
    /// host that are in no key: https://github.com/hephbuild/heph/issues/580
    ///
    /// Run for real through `/usr/bin/env` rather than read back from the
    /// `Command`, which cannot say whether it was cleared. The test process
    /// always has `PATH` and `HOME`, so their absence is the proof.
    #[test]
    fn the_launch_gets_its_declared_env_and_nothing_inherited() {
        assert!(
            std::env::var_os("PATH").is_some(),
            "the test needs an ambient variable to be absent from the launch"
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let declared = BTreeMap::from([
            ("XR_DECLARED".into(), "yes".into()),
            (SOCK_ENV.into(), "/not/this.sock".into()),
        ]);
        let (env, sock) = (Path::new("/usr/bin/env"), Path::new("/s.sock"));
        let out = launch_command(&declared, dir.path(), env, &[], sock)
            .output()
            .expect("run env");
        assert!(out.status.success(), "{out:?}");

        let mut got: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![format!("{SOCK_ENV}=/s.sock"), "XR_DECLARED=yes".to_string()],
            "the launch's environment is exactly what the config declares, with heph's socket"
        );
    }

    /// `launch_env` is optional, so an older `runner.json` without it still
    /// parses.
    #[test]
    fn a_config_without_launch_env_parses() {
        let cfg: SessionConfig =
            serde_json::from_str(r#"{"launch":["/usr/bin/env"]}"#).expect("parse");
        assert!(cfg.launch_env.is_empty());
    }

    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// A `runner.json` is in cache keys, so an empty field must not appear in it.
    #[test]
    fn a_config_writes_only_the_optional_fields_it_uses() {
        let old = r#"{"launch":["/usr/bin/env"],"cwd":null,"launch_env":{"A":"1"}}"#;
        let new = concat!(
            r#"{"launch":["/usr/bin/env"],"cwd":null,"launch_env":{"A":"1"},"#,
            r#""launch_pass_env":["HOME","PATH"],"declared_pass_env":["GOPATH"],"#,
            r#""runtime_pass_env":["PGHOST"],"drop_env":["SHLVL"],"#,
            r#""drop_folders":["project","heph","home","temp","$STATE"],"#,
            r#""recorded_env":{"version":1,"vars":{"CFLAGS":"ab12"}}}"#,
        );
        for text in [old, new] {
            let cfg: SessionConfig = serde_json::from_str(text).expect("parse");
            assert_eq!(serde_json::to_string(&cfg).expect("json"), text);
        }
    }

    #[test]
    fn the_plan_names_the_ca_variables_and_the_folders_of_this_machine() {
        let ca_vars = CaVars::new(["XR_CA".to_string()]);
        let machine = Arc::new(Machine::new(
            MachineConfig::default(),
            ca_vars,
            Path::new("/h"),
        ));
        let runner = SessionRunner::with_socket_root("/ws".into(), "/tmp".into())
            .with_machine(Arc::clone(&machine));
        let cfg = SessionConfig {
            launch_pass_env: names(&["A", "PATH", "XR_NOT_ON_HOST"]),
            runtime_pass_env: names(&["HOME"]),
            launch_env: BTreeMap::from([("A".to_string(), "1".to_string())]),
            drop_folders: BTreeSet::from([DropFolder::Project]),
            recorded_env: Some(RecordedEnv::default()),
            ..SessionConfig::default()
        };
        let host = |name: &str| std::env::var_os(name).filter(|_| name != "XR_NOT_ON_HOST");
        let passed = cfg.passed_to_launch(host);
        assert_eq!(passed, [("PATH".into(), host("PATH").expect("PATH"))]);

        let given = Handoff {
            bundle: "/h/machine/x.pem".into(),
            was: vec![("SSL_CERT_FILE".into(), None)],
        };
        // heph found a CA but could not write the bundle.
        let failed = Handoff {
            bundle: "/h".into(),
            was: Vec::new(),
        };
        for (handoff, ca) in [
            (None, None),
            (Some(&failed), None),
            (Some(&given), Some("/h/machine/x.pem".into())),
        ] {
            let plan = runner.plan(&cfg, Path::new("/elsewhere"), passed.clone(), handoff);
            let plan = plan.expect("plan").expect("asks for a check");
            assert_eq!(plan.given_ca, ca);
            assert_eq!(plan.fill, [("HOME".into(), host("HOME").expect("HOME"))]);
            let check = plan.check.expect("a check");
            assert_eq!(check.ca_vars, names(&["SSL_CERT_FILE", "XR_CA"]));
            for folder in ["/ws".into(), "/elsewhere".into(), machine.dir().into()] {
                let folders = &check.folders;
                assert!(folders.contains(&folder), "{folder:?} in {folders:?}");
            }
        }
    }

    #[test]
    fn a_field_that_needs_the_recorded_environment_is_refused_without_it() {
        let runner = SessionRunner::with_socket_root("/ws".into(), "/tmp".into());
        let plan = |cfg: SessionConfig| runner.plan(&cfg, Path::new("/"), Vec::new(), None);
        assert!(plan(SessionConfig::default()).expect("plan").is_none());
        let none = SessionConfig::default;
        for (field, cfg) in [
            (
                "`declared_pass_env`",
                SessionConfig {
                    declared_pass_env: names(&["GOPATH"]),
                    ..none()
                },
            ),
            (
                "`drop_env`",
                SessionConfig {
                    drop_env: names(&["SHLVL"]),
                    ..none()
                },
            ),
        ] {
            let err = plan(cfg).expect_err("refused").to_string();
            assert!(err.contains(field), "{err}");
            assert!(err.contains("`recorded_env`"), "{err}");
        }
    }

    /// [`launch_checked_in`] a folder of its own.
    async fn launch_checked(script: &str, then: impl FnOnce(&Path)) -> String {
        let root = tempfile::tempdir_in("/tmp").expect("tempdir");
        launch_checked_in(root.path(), script, then).await
    }

    /// Run a launch that stands in for one with an agent. `then` gets the path
    /// of the socket after the script calls `up`. `refuse` ends the launch, so a
    /// script calls `up` first. The sockets are below `root`.
    async fn launch_checked_in(root: &Path, script: &str, then: impl FnOnce(&Path)) -> String {
        let up = root.join("up");
        _ = std::fs::remove_file(&up);
        let script = format!(
            r#"put() {{ echo "$1" > "$2.new"; /bin/mv "$2.new" "$2"; }}
               up() {{ put "$HEPH_RUNNER_SOCK" "$UP"; }}
               refuse() {{ put "$1" "${{HEPH_RUNNER_SOCK%.sock}}.refusal"; }}
               {script}
               exec /bin/sleep 60"#
        );
        let cfg = SessionConfig {
            launch: ["/bin/sh", "-c", &script].map(String::from).to_vec(),
            launch_env: BTreeMap::from([("UP".to_string(), up.display().to_string())]),
            recorded_env: Some(RecordedEnv::default()),
            ..SessionConfig::default()
        };
        let runner = SessionRunner::with_socket_root(root.into(), root.into());
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let ctx = RunnerCtx::new("//r:r", "fp", &serde_json::Value::Null, &ctoken);
        let started = async {
            while !up.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let socket = std::fs::read_to_string(&up).expect("the socket's path");
            then(Path::new(socket.trim()));
        };
        let launch = tokio::time::timeout(Duration::from_secs(30), runner.launch(&ctx, &cfg));
        let (launched, ()) = tokio::join!(launch, started);
        let err = launched.expect("it does not hang").err().expect("refused");
        assert!(runner.live.lock().expect("lock").is_empty());
        format!("{err:#}")
    }

    /// Without the file, heph waits for a launch command that hides the exit of
    /// its agent.
    #[tokio::test]
    async fn a_refusal_ends_a_launch_that_outlives_its_agent() {
        let err = launch_checked("up; refuse 'extra: A'", |_| {}).await;
        assert_eq!(err, "runner //r:r: extra: A\n");
    }

    #[tokio::test]
    async fn an_agent_that_leaves_the_plan_unread_is_refused() {
        let mut listener = None;
        let err = launch_checked("up", |socket| {
            listener = Some(std::os::unix::net::UnixListener::bind(socket).expect("bind"));
        })
        .await;
        assert!(err.contains("did not check its environment"), "{err}");
    }

    /// Something else can delete the plan, for example the user or another heph.
    #[tokio::test]
    async fn an_agent_that_says_nothing_of_a_missing_plan_is_refused() {
        let mut listener = None;
        let script = r#"/bin/rm "${HEPH_RUNNER_SOCK%.sock}.plan"; up"#;
        let err = launch_checked(script, |socket| {
            listener = Some(std::os::unix::net::UnixListener::bind(socket).expect("bind"));
        })
        .await;
        assert!(err.contains("did not check its environment"), "{err}");
    }

    const REFUSE: &str = "up; refuse no";

    /// With one name, the end of the first launch deletes the plan of the second. Two
    /// containers can share `/tmp` and have equal process numbers, so the number is
    /// not enough.
    #[tokio::test]
    async fn two_launches_of_one_runner_have_different_files() {
        let root = tempfile::tempdir_in("/tmp").expect("tempdir");
        let mut sockets = BTreeSet::new();
        for _ in 0..2 {
            launch_checked_in(root.path(), REFUSE, |socket| {
                sockets.insert(socket.to_path_buf());
            })
            .await;
        }
        assert_eq!(sockets.len(), 2, "{sockets:?}");
        for socket in &sockets {
            let stem = socket.file_stem().and_then(OsStr::to_str).expect("a name");
            let random = stem.rsplit('-').next().expect("a last part");
            // A counter is short, and starts again in each process.
            assert_eq!(random.len(), 16, "{stem}");
        }
    }

    /// The files hold values of the environment. A heph in another container looks
    /// dead from here, so only the age of a file shows that no launch needs it.
    #[tokio::test]
    async fn a_launch_deletes_the_old_files_of_a_dead_heph_and_no_others() {
        let root = tempfile::tempdir_in("/tmp").expect("tempdir");
        let mut child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn");
        let (dead, mine) = (child.id(), std::process::id());
        child.wait().expect("wait");
        let digest = "0123456789abcdef";
        let any = private_socket_path(root.path(), "any").expect("a folder");
        let folder = any.parent().expect("a folder");
        let (old, new) = ("00000000000000aa", "00000000000000bb");
        let stay = [
            format!("{digest}-{dead}-{new}.plan"),
            format!("{digest}-{mine}-{old}.plan"),
            format!("{digest}-{dead}-{old}.txt"),
            format!("{digest}-{old}.plan"),
            format!("cred-{dead}-{old}.sock"),
            format!("notes-{dead}-{old}.plan"),
        ];
        let go =
            ["plan", "env", "cas", "refusal"].map(|ext| format!("{digest}-{dead}-{old}.{ext}"));
        let long_ago = std::time::SystemTime::now() - HANDSHAKE_TIMEOUT - Duration::from_secs(1);
        for name in stay.iter().chain(&go) {
            let file = std::fs::File::create(folder.join(name)).expect("create");
            if name.contains(old) {
                file.set_modified(long_ago).expect("set the time");
            }
        }
        launch_checked_in(root.path(), REFUSE, |_| {}).await;
        let left = std::fs::read_dir(folder).expect("list");
        let left: BTreeSet<_> = left
            .map(|e| e.expect("entry").file_name().into_string().expect("utf-8"))
            .collect();
        assert_eq!(left, BTreeSet::from(stay));
    }

    /// A bare launch program with no declared `PATH` would be searched for on
    /// libc's default path and fail as a bare ENOENT. It is refused up front,
    /// naming the cause. An older `runner.json` without `launch_env` hits this
    /// first.
    #[test]
    fn a_bare_launch_program_without_a_declared_path_is_refused_with_the_cause() {
        let cfg = SessionConfig {
            launch: vec!["devenv".to_string(), "shell".to_string(), "--".to_string()],
            launch_env: BTreeMap::from([("HOME".to_string(), "/h".to_string())]),
            ..SessionConfig::default()
        };
        let argv = |cfg: &SessionConfig| {
            build_launch_argv(cfg, Path::new("/heph"), Path::new("/s.sock"), false)
        };
        let err = argv(&cfg).expect_err("a bare name needs a PATH to be found on");
        let msg = format!("{err:#}");
        assert!(msg.contains("\"devenv\""), "{msg}");
        assert!(msg.contains("launch_env"), "{msg}");
        assert!(msg.contains("PATH"), "{msg}");

        let cfg = SessionConfig {
            launch_pass_env: BTreeSet::from(["PATH".to_string()]),
            ..cfg
        };
        argv(&cfg).expect("host PATH");

        // An absolute program needs no PATH.
        let cfg = SessionConfig {
            launch: vec!["/usr/bin/env".to_string()],
            ..SessionConfig::default()
        };
        argv(&cfg).expect("absolute");
    }

    /// A token that is cancelled once `0` exists.
    #[derive(Clone)]
    struct CancelledBy(PathBuf);

    impl hcore::hasync::Cancellable for CancelledBy {
        fn is_cancelled(&self) -> bool {
            self.0.exists()
        }
        fn timed_out(&self) -> bool {
            false
        }
        fn cancelled(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(std::future::pending())
        }
        fn clone_arc(&self) -> Arc<dyn hcore::hasync::Cancellable + Send + Sync> {
            Arc::new(self.clone())
        }
    }

    /// A launch that failed was waited for, so its number may belong to another
    /// process by the time heph shuts down. `shutdown` must not signal it.
    #[tokio::test]
    async fn a_failed_launch_leaves_no_number_to_signal() {
        for (how, then) in [("exits", "exit 3"), ("is cancelled", "exec /bin/cat")] {
            let dir = tempfile::Builder::new()
                .prefix("hs")
                .tempdir_in("/tmp")
                .expect("tempdir");
            let pid_file = dir.path().join("pid");
            let script = format!("echo $$ > pid.new; /bin/mv pid.new pid; {then}");
            let cfg = SessionConfig {
                launch: vec!["/bin/sh".to_string(), "-c".to_string(), script],
                cwd: Some(dir.path().to_string_lossy().into_owned()),
                ..SessionConfig::default()
            };
            let never = dir.path().join("never");
            let ctoken = CancelledBy(if then == "exit 3" {
                never
            } else {
                pid_file.clone()
            });
            let root = dir.path().to_path_buf();
            let runner = SessionRunner::with_socket_root(root.clone(), root);
            let ctx = RunnerCtx {
                addr: "//:env",
                fingerprint: "f",
                config: &serde_json::Value::Null,
                visible_dirs: &[],
                request_id: None,
                ctoken: &ctoken,
                tty: false,
            };
            assert!(runner.launch(&ctx, &cfg).await.is_err(), "{how}");

            let pid: i32 = std::fs::read_to_string(&pid_file)
                .expect("the launch wrote its pid")
                .trim()
                .parse()
                .expect("a pid");
            assert_eq!(
                has_exited(pid),
                Err(rustix::io::Errno::CHILD),
                "a launch that {how} is reaped, so its number is free"
            );
            let live: Vec<i32> = runner
                .live
                .lock()
                .expect("lock")
                .iter()
                .map(|l| l.pgid)
                .collect();
            assert_eq!(live, [] as [i32; 0], "a launch that {how} is still listed");
        }
    }

    /// An agent lives as long as heph does: a pipe it was given by accident
    /// would never end (`hproc::descriptors`).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn an_agent_is_not_given_a_half_open_pipe() {
        let root = tempfile::tempdir_in("/tmp").expect("tempdir");
        let up = root.path().join("up");
        // Stands in for the agent, and never opens its socket.
        let cfg = SessionConfig {
            launch: ["/bin/sh", "-c", "echo > \"$UP\"; exec /bin/sleep 30"]
                .map(String::from)
                .to_vec(),
            launch_env: BTreeMap::from([("UP".to_string(), up.display().to_string())]),
            ..SessionConfig::default()
        };
        let runner =
            SessionRunner::with_socket_root(root.path().to_path_buf(), root.path().to_path_buf());
        let ctx = RunnerCtx {
            addr: "//r:r",
            fingerprint: "fp",
            config: &serde_json::Value::Null,
            visible_dirs: &[],
            request_id: None,
            ctoken: &hcore::hasync::StdCancellationToken::new(),
            tty: false,
        };
        let pipe = hproc::descriptors::testing::HalfOpenPipe::open();
        let started = async {
            while !up.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            res = runner.launch(&ctx, &cfg) => panic!("it has no socket: {:?}", res.err()),
            () = started => {}
        }
        let ended = pipe.ends_once_closed();
        runner.shutdown();
        assert!(ended, "the agent holds a stranger's pipe");
    }

    /// No `cwd` means `/`, not the directory heph was started from: the
    /// environment a launch like `devenv shell` enters depends on where it runs.
    #[test]
    fn a_launch_without_cwd_runs_in_root() {
        let cfg = SessionConfig {
            launch: vec!["/bin/pwd".to_string()],
            ..SessionConfig::default()
        };
        let cwd = launch_dir(Path::new("/ws"), cfg.cwd.as_deref()).expect("no cwd");
        let (pwd, sock) = (Path::new("/bin/pwd"), Path::new("/s.sock"));
        let out = launch_command(&BTreeMap::new(), &cwd, pwd, &[], sock)
            .output()
            .expect("run pwd");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "/");
    }

    /// An absolute `cwd` is as written, whatever it is. A relative one is in the
    /// workspace, by its text alone, and refused where that leaves it.
    #[test]
    fn a_relative_cwd_is_inside_the_workspace() {
        let dir = |cwd| launch_dir(Path::new("/ws"), Some(cwd));
        for (cwd, want) in [
            ("/repo/../p", "/repo/../p"),
            ("p", "/ws/p"),
            ("./p//q/", "/ws/p/q"),
            ("p/../q", "/ws/q"),
            ("...", "/ws/..."),
            (".", "/ws"),
            ("", "/ws"),
        ] {
            assert_eq!(dir(cwd).expect(cwd), Path::new(want), "{cwd:?}");
        }
        for cwd in ["..", "../ws", "p/../..", "p/../../ws/p"] {
            let e = dir(cwd).expect_err(cwd).to_string();
            assert!(e.contains(&format!("{cwd:?} leaves the workspace")), "{e}");
        }
    }
}
