//! `Engine::invoke`: how an entrypoint target runs. An entrypoint is a target
//! whose def has
//! [`TargetDef::entrypoint`](crate::engine::driver::targetdef::TargetDef::entrypoint)
//! set, from `entrypoint = True` on exec/bash or any driver's equivalent.
//!
//! An entrypoint is *invoked*, not built: it runs through its driver's
//! ordinary `run` (or `run_shell`) in its own sandbox, with
//! [`RunOptions`](crate::engine::driver::RunOptions) that hand it the
//! caller's cwd (per [`Workdir`]), environment, args and terminal. It is never
//! cached and never anyone's input.
//!
//! `invoke` does these steps in order:
//!
//! 1. It resolves the def, and refuses undeclared args before any dep builds.
//! 2. It builds the closure through the ordinary `result_addr`, and drains the
//!    cache writes those builds queued.
//! 3. It asks for the target's `approval` if it requires one.
//! 4. It runs the shared sandbox block ([`Engine::run_in_sandbox`]) with an
//!    invocation lease.
//!
//! Unlike `execute`, it does not use the request memoizer (two calls in one
//! process are two runs), the per-address execute lock or the worker permit,
//! and it never writes the entrypoint itself to the cache. The engine installs
//! no signal handler: the caller hands in the relay's receiver and the
//! dispositions.

use crate::engine::Engine;
use crate::engine::InteractiveWrapper;
use crate::engine::driver::targetdef::{Entrypoint, Workdir};
use crate::engine::driver::{
    Disposition, Foreground, Handover, RunOptions, RunStdio, Signal, SignalReceiver, ToolExited,
};
use crate::engine::execute::{SandboxLease, SandboxRun};
use crate::engine::invoke_sandbox::{
    BUILD_SANDBOX_PREFIX, IdLock, IdLockError, InvocationHolder, InvocationId, InvokeSandbox,
    invoke_parent,
};
use crate::engine::link::LinkedTargetDef;
use crate::engine::request_state::RequestState;
use crate::engine::result::{OutputMatcher, ResultOptions};
use anyhow::Context;
use hcore::process::Exit;
use hmodel::htaddr::Addr;
use hplugin::diagnostic::{Boundary, StageContext};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What the CLI asks for: an address, and everything about the caller.
///
/// `#[non_exhaustive]`: built with [`InvokeRequest::new`] and the `with_*`
/// setters. Not `Clone` (the signal receiver moves into the run); `Debug`
/// prints the environment's keys only.
#[non_exhaustive]
pub struct InvokeRequest {
    pub addr: Addr,
    /// The trailing args after `--`, in order. Refused unless the target
    /// declared it takes them.
    pub args: Vec<OsString>,
    /// The caller's raw cwd, captured at startup; may be outside the
    /// workspace. Where a `workdir = "caller"` tool runs.
    pub cwd: PathBuf,
    /// The caller's whole environment, byte for byte: the bottom layer of the
    /// tool's, under the target's own env. `HEPH_ROOT` is appended to it.
    pub env: Vec<(OsString, OsString)>,
    /// `heph run --shell`: the driver's `run_shell` instead of `run`.
    pub shell: bool,
    /// Signals the caller relays to the tool while it runs. A closed channel
    /// is "no more signals", never a cancel.
    pub signals: SignalReceiver,
    /// Dispositions the tool gets before it execs: what the caller recorded
    /// at startup.
    pub dispositions: Vec<(Signal, Disposition)>,
    /// The open-file soft limit the tool execs with: what the caller recorded
    /// at startup, before heph raised its own. `None` leaves heph's.
    pub nofile: Option<u64>,
    /// The signals blocked in the tool at exec: the caller's recorded mask.
    pub blocked: Vec<Signal>,
    /// Wraps the driver's run, as for a build: the CLI pauses its TUI here.
    /// The streams it hands in are ignored: the tool inherits heph's fds.
    pub wrapper: Option<InteractiveWrapper>,
    /// Run once the closure is materialized, right before the driver spawns
    /// the tool: where the CLI stops treating Ctrl-C as "cancel".
    pub handover: Option<Handover>,
    /// Run once the tool has exited, by the driver that reaped it
    /// ([`Foreground::on_exit`]): where the CLI stops reading a signal as the
    /// user cancelling the tool. A loaded plugin's driver fires it too, with
    /// the protocol's `EventRequest.Exited`. A run that never fires it (one
    /// that failed before the tool, or whose wait was cancelled) is marked
    /// exited by the caller once `invoke` returns.
    pub on_exit: Option<ToolExited>,
    /// The ports bound for the target's endpoints, by name: what
    /// `${endpoint:<name>}` renders in this run. Only this run's `RunRequest`
    /// carries it, never the request's shared state, so no dep sees it.
    pub endpoints: hplugin::driver::EndpointBinding,
    /// `heph run --invocation <ID>`: the sandbox is `id-<ID>` under the
    /// invocation parent instead of a random name.
    pub invocation: Option<InvocationId>,
    /// This process's session, written into the ID's lock file for a
    /// refused second owner to name. Never reaches the tool.
    pub holder_session: Option<String>,
    /// Told what the run bound right before the driver runs, beside the
    /// [`InvocationStart`](hcore::events::BuildEventKind::InvocationStart)
    /// event: where the CLI takes the lines it prints once its TUI is down.
    pub on_start: Option<InvocationStartHook>,
}

/// What an invocation bound, as its tool is about to start: the typed form
/// of the [`InvocationStart`](hcore::events::BuildEventKind::InvocationStart)
/// event. Runtime-only: none of it reaches a hash or the target's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvocationStarted {
    /// Every declared endpoint, in name order, at the port this run bound.
    pub endpoints: Vec<hcore::events::BoundEndpoint>,
    /// `--invocation`'s ID, when the client named the sandbox.
    pub invocation: Option<InvocationId>,
    /// The invocation's sandbox, `<home>/sandbox/…`: an invocation never goes
    /// through FUSE, so this is where the tool runs, on every platform.
    pub sandbox: PathBuf,
}

/// [`InvokeRequest::on_start`]: called once, with what the run bound.
pub struct InvocationStartHook(Box<dyn FnOnce(&InvocationStarted) + Send>);

impl InvocationStartHook {
    pub fn new(f: impl FnOnce(&InvocationStarted) + Send + 'static) -> Self {
        Self(Box::new(f))
    }
}

impl std::fmt::Debug for InvocationStartHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InvocationStartHook")
    }
}

impl InvokeRequest {
    /// A request with no args, no shell, a closed signal channel, no
    /// dispositions and no wrapper.
    pub fn new(addr: Addr, cwd: impl Into<PathBuf>, env: Vec<(OsString, OsString)>) -> Self {
        let (_closed, signals) = crate::engine::driver::signal_channel();
        Self {
            addr,
            args: Vec::new(),
            cwd: cwd.into(),
            env,
            shell: false,
            signals,
            dispositions: Vec::new(),
            nofile: None,
            blocked: Vec::new(),
            wrapper: None,
            handover: None,
            on_exit: None,
            endpoints: hplugin::driver::EndpointBinding::default(),
            invocation: None,
            holder_session: None,
            on_start: None,
        }
    }

    /// The ports the client chose (`--endpoint`). Every name must be
    /// declared; an endpoint left out binds its declared default.
    pub fn with_endpoints(mut self, endpoints: hplugin::driver::EndpointBinding) -> Self {
        self.endpoints = endpoints;
        self
    }

    pub fn with_on_start(mut self, on_start: InvocationStartHook) -> Self {
        self.on_start = Some(on_start);
        self
    }

    /// Name the invocation's sandbox `id-<ID>`; `holder_session` is what a
    /// refused second owner of the ID is told holds it.
    pub fn with_invocation(mut self, id: InvocationId, holder_session: Option<String>) -> Self {
        self.invocation = Some(id);
        self.holder_session = holder_session;
        self
    }

    pub fn with_on_exit(mut self, on_exit: ToolExited) -> Self {
        self.on_exit = Some(on_exit);
        self
    }

    pub fn with_nofile(mut self, nofile: Option<u64>) -> Self {
        self.nofile = nofile;
        self
    }

    pub fn with_blocked(mut self, blocked: Vec<Signal>) -> Self {
        self.blocked = blocked;
        self
    }

    pub fn with_handover(mut self, handover: Handover) -> Self {
        self.handover = Some(handover);
        self
    }

    pub fn with_args(mut self, args: Vec<OsString>) -> Self {
        self.args = args;
        self
    }

    pub fn with_shell(mut self, shell: bool) -> Self {
        self.shell = shell;
        self
    }

    pub fn with_signals(mut self, signals: SignalReceiver) -> Self {
        self.signals = signals;
        self
    }

    pub fn with_dispositions(mut self, dispositions: Vec<(Signal, Disposition)>) -> Self {
        self.dispositions = dispositions;
        self
    }

    pub fn with_wrapper(mut self, wrapper: InteractiveWrapper) -> Self {
        self.wrapper = Some(wrapper);
        self
    }
}

impl std::fmt::Debug for InvokeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Keys only: a value is the caller's, and may be a token.
        let env_keys: Vec<_> = self.env.iter().map(|(k, _)| k).collect();
        f.debug_struct("InvokeRequest")
            .field("addr", &self.addr)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env_keys", &env_keys)
            .field("shell", &self.shell)
            .field("dispositions", &self.dispositions)
            .field("nofile", &self.nofile)
            .field("blocked", &self.blocked)
            .field("wrapper", &self.wrapper.is_some())
            .field("handover", &self.handover.is_some())
            .field("on_exit", &self.on_exit.is_some())
            .field("invocation", &self.invocation)
            .field("endpoints", &self.endpoints)
            .field("on_start", &self.on_start.is_some())
            .finish_non_exhaustive()
    }
}

/// How an invocation that got past resolution ended. A failure *before*
/// the target resolved to an entrypoint is `invoke`'s `Err` instead.
///
/// For the binary: `Exited(Exit::Code(0))` exits 0; any other `Exited`
/// prints the status on one line and exits 1 (130 when heph received the
/// stop); `Failed` prints its box and exits 1 (130 on cancel); `invoke`'s
/// `Err` exits 1.
#[derive(Debug)]
#[non_exhaustive]
pub enum InvokeOutcome {
    /// The tool ran, and this is how it ended.
    Exited(Exit),
    /// heph failed after the target resolved to an entrypoint: a dep build,
    /// a refused arg, materializing the closure, credentials, the spawn
    /// itself (ENOENT/EACCES), or a cancellation before the tool exited. The
    /// error has no exit status of the tool's in it.
    Failed(anyhow::Error),
}

/// An entrypoint named as some target's input, which is refused.
#[derive(Debug, thiserror::Error)]
#[error(
    "{entrypoint} is an entrypoint (`entrypoint = True`) and cannot be an input{}: an entrypoint runs in \
     the caller's working directory and environment, so a build step depending on it could run \
     something outside any sandbox. Depend on what it runs instead",
    consumer_clause(.consumer.as_ref())
)]
pub struct EntrypointAsInput {
    pub entrypoint: Addr,
    /// The refused input's origin id: internal correlation, never said in
    /// the message (an origin id never reaches a user).
    pub origin_id: String,
    pub consumer: Option<Addr>,
}

fn consumer_clause(consumer: Option<&Addr>) -> String {
    match consumer {
        Some(c) => format!(" (of {c})"),
        None => String::new(),
    }
}

impl EntrypointAsInput {
    /// Name the consumer on an [`EntrypointAsInput`] that does not yet, and
    /// pass any other error through.
    pub(crate) fn name_consumer(e: anyhow::Error, consumer: &Addr) -> anyhow::Error {
        match e.downcast::<EntrypointAsInput>() {
            Ok(mut refused) => {
                refused.consumer.get_or_insert_with(|| consumer.clone());
                refused.into()
            }
            Err(e) => e,
        }
    }
}

/// An entrypoint reached by a build: a direct `result_addr`, a multi-target
/// selection, or anything else that would execute it. An entrypoint is only
/// ever invoked, on its own.
#[derive(Debug, thiserror::Error)]
#[error(
    "{addr} is an entrypoint (`entrypoint = True`){}: it is invoked on its own with `heph run {addr}`, \
     never built, and never as part of a multi-target selection. Select it alone, or select what it runs",
    selection_clause(*.selected)
)]
pub struct EntrypointNotBuildable {
    pub addr: Addr,
    /// How many targets the selection that reached it resolved to, once the
    /// walk knows; `None` for a direct build of the address.
    pub selected: Option<usize>,
}

fn selection_clause(selected: Option<usize>) -> String {
    match selected {
        Some(1) => ", the only target the selection resolved to".to_string(),
        Some(n) => format!(", one of the {n} targets the selection resolved to"),
        None => String::new(),
    }
}

impl EntrypointNotBuildable {
    /// Name the selection's size on an [`EntrypointNotBuildable`] in `e`'s
    /// chain, and leave any other error alone.
    pub(crate) fn name_selection(mut e: anyhow::Error, selected: usize) -> anyhow::Error {
        if let Some(refused) = e.downcast_mut::<EntrypointNotBuildable>() {
            refused.selected = Some(selected);
        }
        e
    }
}

/// Trailing args for an entrypoint that did not declare `args = True`.
#[derive(Debug, thiserror::Error)]
#[error(
    "{addr} takes no arguments, but was given {count}. Declare `args = True` on it to pass the \
     arguments after `--` to the program"
)]
pub struct UndeclaredArgs {
    pub addr: Addr,
    pub count: usize,
}

/// `--invocation <ID>` naming an ID a live invocation of the same target
/// holds: its run, or a dropped run's teardown that has not finished. Exit 1,
/// like every refusal. The holder's details are read from what it wrote into
/// the ID's lock file, so they may be missing.
#[derive(Debug, thiserror::Error)]
#[error(
    "{addr}: the invocation ID `{invocation}` is in use by a live invocation{}; pick a fresh ID \
     (a client uses a new one per session){}",
    holder_clause(*.holder_pid, .holder_session.as_deref()),
    holder_hint(*.holder_pid, .holder_session.as_deref())
)]
pub struct InvocationInUse {
    pub addr: Addr,
    pub invocation: InvocationId,
    pub holder_pid: Option<u32>,
    pub holder_session: Option<String>,
}

impl InvocationInUse {
    /// What to do about it, as a typed hint (`fresh_invocation_id`): a
    /// `--json` client reads the kind, never the message.
    pub fn hint(&self) -> hcore::diagnostic::Hint {
        hcore::diagnostic::Hint::new(
            hcore::diagnostic::HintKind::FreshInvocationId,
            format!(
                // `holder_hint` starts with its own separator (", or stop
                // pid N", "; see …"), or is empty.
                "pass a different `--invocation <ID>` (a client uses a new one per session){}",
                holder_hint(self.holder_pid, self.holder_session.as_deref())
            ),
        )
    }
}

/// The failure record of `addr`'s own invocation failing with `e` (an
/// entrypoint refused before or around its run, e.g. [`InvocationInUse`]).
/// `addr` is the culprit and the entry, reached from itself, and the record is
/// scrubbed of what the request handed it. A caller uses it to report an
/// invocation's own failure in the shape every other failure takes.
pub fn invocation_failure_record(
    rs: &RequestState,
    addr: &Addr,
    e: &anyhow::Error,
) -> hcore::failure::FailureRecord {
    let mut record = crate::engine::failure_record::compact(
        e,
        &hplugin::error::Culprit::Target(addr.clone()),
        addr,
        &rs.scrub_for(&[addr]),
    );
    record.path = vec![addr.format()];
    record
}

fn holder_clause(pid: Option<u32>, session: Option<&str>) -> String {
    match (pid, session) {
        (Some(p), Some(s)) => format!(" (pid {p}, session {s})"),
        (Some(p), None) => format!(" (pid {p})"),
        (None, Some(s)) => format!(" (session {s})"),
        (None, None) => String::new(),
    }
}

/// What else the user can do about the holder, from what it stamped.
fn holder_hint(pid: Option<u32>, session: Option<&str>) -> String {
    let stop = pid.map(|p| format!(", or stop pid {p}"));
    let show = session.map(|s| format!("; see `heph session show {s}`"));
    format!("{}{}", stop.unwrap_or_default(), show.unwrap_or_default())
}

/// The run's whole binding: the client's ports (`overrides`) over every
/// declared endpoint's default. Refuses an override naming an endpoint the
/// target does not declare, and lists the ones it does. Also refuses two
/// endpoints on one port, whether each got it by override or by default:
/// one of the two binds would fail inside the target, after the build.
fn bind_endpoints(
    addr: &Addr,
    overrides: &hplugin::driver::EndpointBinding,
    declared: &[hplugin::provider::EndpointSpec],
) -> anyhow::Result<hplugin::driver::EndpointBinding> {
    for (name, port) in overrides.iter() {
        if !declared.iter().any(|e| e.name == *name) {
            anyhow::bail!(
                "{addr}: --endpoint {name}={port} names an endpoint the target does not declare; \
                 it declares {}",
                crate::engine::result::declared_names(declared)
            );
        }
    }
    let binding = hplugin::driver::EndpointBinding::new(declared.iter().map(|e| {
        (
            e.name.clone(),
            overrides.port(e.name.as_str()).unwrap_or(e.port),
        )
    }));
    let how = |name: &str| match overrides.port(name) {
        Some(_) => "by --endpoint",
        None => "by default",
    };
    let mut by_port = std::collections::BTreeMap::new();
    for (name, port) in binding.iter() {
        if let Some(first) = by_port.insert(port, name) {
            anyhow::bail!(
                "{addr}: endpoints `{first}` ({}) and `{name}` ({}) would both bind port {port}; \
                 give one of them another port with --endpoint <name>=<port>",
                how(first.as_str()),
                how(name.as_str()),
            );
        }
    }
    Ok(binding)
}

/// Every endpoint of `binding`, in its name order (it covers every declared
/// endpoint), with its declared protocol and bound address: what the start
/// event and `--prepare` report.
fn bound_endpoints(
    binding: &hplugin::driver::EndpointBinding,
    declared: &[hplugin::provider::EndpointSpec],
) -> Vec<hcore::events::BoundEndpoint> {
    binding
        .iter()
        .map(|(name, port)| hcore::events::BoundEndpoint {
            name: name.to_string(),
            protocol: declared
                .iter()
                .find(|e| e.name == *name)
                .map(|e| e.protocol.to_string())
                .unwrap_or_default(),
            address: hplugin::driver::EndpointBinding::address(port),
        })
        .collect()
}

/// An entrypoint resolved, under the request that tracks it.
struct ResolvedEntrypoint {
    rs: Arc<RequestState>,
    spec: Arc<crate::engine::EngineTargetSpec>,
    target: Arc<crate::engine::driver::targetdef::TargetDef>,
    entrypoint: crate::engine::driver::targetdef::Entrypoint,
}

/// What [`Engine::check_invocation`] settled before anything builds.
struct InvocationChecked {
    endpoints: hplugin::driver::EndpointBinding,
    driver: Arc<crate::engine::engine::Driver>,
    pty_offered: bool,
}

/// `heph run <addr> --invocation <ID> --prepare`'s question.
#[derive(Debug)]
#[non_exhaustive]
pub struct PrepareRequest {
    pub addr: Addr,
    /// The trailing args after `--`: refused, as for a run, unless the
    /// target takes them. Not otherwise read.
    pub args: Vec<OsString>,
    /// `--endpoint`'s ports, bound over the declared defaults as a run binds
    /// them.
    pub endpoints: hplugin::driver::EndpointBinding,
    pub invocation: InvocationId,
}

impl PrepareRequest {
    pub fn new(
        addr: Addr,
        args: Vec<OsString>,
        endpoints: hplugin::driver::EndpointBinding,
        invocation: InvocationId,
    ) -> Self {
        Self {
            addr,
            args,
            endpoints,
            invocation,
        }
    }
}

/// What a client needs to attach to the run with the same ID: predictions,
/// which exist once that run has staged its inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedInvocation {
    pub invocation: InvocationId,
    /// The workspace dir inside the invocation's sandbox, `<sandbox>/ws`,
    /// under `<home>/sandbox` (an invocation never goes through FUSE).
    pub sandbox_ws: PathBuf,
    /// Every declared endpoint, in name order.
    pub endpoints: Vec<PreparedEndpoint>,
}

/// One endpoint of a [`PreparedInvocation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedEndpoint {
    pub bound: hcore::events::BoundEndpoint,
    /// Where the endpoint's `program` dep's single output is staged in the
    /// sandbox; `None` when it names none.
    pub program: Option<PathBuf>,
}

impl Engine {
    /// Whether `addr` is an entrypoint: its def's attribute. Resolves (parses)
    /// its def, which builds nothing.
    pub async fn is_entrypoint(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<bool> {
        let def = Arc::clone(self).get_def(rs.clone(), addr).await?;
        Ok(def.target_def.entrypoint.is_some())
    }

    /// Refuse an entrypoint reached by a multi-target selection, before
    /// anything of it builds.
    pub(crate) async fn refuse_entrypoint_in_selection(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<()> {
        if self.is_entrypoint(rs, addr).await? {
            return Err(EntrypointNotBuildable {
                addr: addr.clone(),
                selected: None,
            }
            .into());
        }
        Ok(())
    }

    /// Run `req.addr`, an entrypoint: see the module docs. `Err` is a failure
    /// before the target resolved to an entrypoint; everything after is an
    /// [`InvokeOutcome`].
    pub async fn invoke(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        req: InvokeRequest,
    ) -> anyhow::Result<InvokeOutcome> {
        let ResolvedEntrypoint {
            rs,
            spec,
            target,
            entrypoint,
        } = self.resolve_entrypoint(rs, &req.addr).await?;
        let res = self
            .invoke_resolved(&rs, &spec, target, entrypoint, req)
            .await;
        Ok(match res {
            Ok(Ok(())) => InvokeOutcome::Exited(Exit::Code(0)),
            // Only the driver's own run is read for a process exit.
            Ok(Err(e)) => match hplugin::error::process_exit(&e) {
                Some(exit) if exit.is_failure_status() => InvokeOutcome::Exited(exit),
                // A status no failed process can have (a plugin's code 0 or
                // 300, a SIGSTOP): heph cannot exit with it, so it is heph's
                // failure, with the driver's message.
                Some(exit) => InvokeOutcome::Failed(e.context(format!(
                    "the driver reported the impossible exit status {exit:?} for a failed run"
                ))),
                None => InvokeOutcome::Failed(e),
            },
            Err(e) => InvokeOutcome::Failed(e),
        })
    }

    /// `addr`'s spec, def and entrypoint attribute, under a request that
    /// tracks it as the invocation's root. Refuses a target that is not an
    /// entrypoint.
    async fn resolve_entrypoint(
        self: &Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<ResolvedEntrypoint> {
        // The entrypoint itself never reaches the place in `inner_result_addr`
        // that opens a shell: a shell into it is `req.shell`, the driver's
        // `run_shell` on the handover's PTY. A `--shell=` naming one of its
        // deps does open there, as those deps build below.
        rs.track_dep(addr).map_err(anyhow::Error::new)?;
        let rs = rs.with_parent(addr.clone());

        let spec = Arc::clone(self).get_spec_no_track(rs.clone(), addr).await?;
        let def = Arc::clone(self).get_def_no_track(rs.clone(), addr).await?;
        let target = Arc::clone(&def.target_def);
        let Some(entrypoint) = target.entrypoint else {
            anyhow::bail!(
                "{addr} is not an entrypoint; declare `entrypoint = True` on an exec or bash \
                 target to invoke it"
            );
        };
        Ok(ResolvedEntrypoint {
            rs,
            spec,
            target,
            entrypoint,
        })
    }

    /// `heph run <addr> --invocation <ID> --prepare`: build everything the
    /// invocation needs, exactly as [`invoke`](Self::invoke) does before it
    /// runs, and say where the run with this ID will put things. Invokes
    /// nothing: no sandbox, no ID lock (so a live holder of the ID does not
    /// refuse it), no scratch guard, no credential.
    ///
    /// The paths are a function of the home, the address, the ID and the
    /// `program` deps' declared outputs. They come from the same functions
    /// the run's sandbox and the bridge's staging use, so they agree.
    pub async fn prepare_invocation(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        req: PrepareRequest,
    ) -> anyhow::Result<PreparedInvocation> {
        let ResolvedEntrypoint {
            rs,
            spec,
            target,
            entrypoint,
        } = self.resolve_entrypoint(rs, &req.addr).await?;
        let addr = &req.addr;
        let checked = self.check_invocation(
            addr,
            &spec,
            entrypoint,
            req.args.len(),
            &req.endpoints,
            false,
        )?;
        // Runs nothing, so an `approval` is not asked for here.
        let (inputs, _linked) = self.build_closure(&rs, addr, &target).await?;

        // The plain path: an invocation never goes through FUSE.
        let sandbox = invoke_parent(&self.home, addr).join(req.invocation.dir_name());
        let ws = hdriver_support::driver_managed::ws_dir(&sandbox);
        let declared = spec.meta.as_deref().map_or(&[][..], |m| &m.endpoints[..]);
        let mut endpoints = Vec::with_capacity(declared.len());
        for bound in bound_endpoints(&checked.endpoints, declared) {
            let program = match declared
                .iter()
                .find(|e| e.name.as_str() == bound.name)
                .and_then(|e| e.program.as_ref())
            {
                None => None,
                Some(program) => Some(
                    self.staged_program(&rs, addr, &target, &inputs, program, &sandbox, &ws)
                        .await
                        .with_context(|| {
                            format!("{addr}: endpoint `{}`'s program {program}", bound.name)
                        })?,
                ),
            };
            endpoints.push(PreparedEndpoint { bound, program });
        }
        Ok(PreparedInvocation {
            invocation: req.invocation,
            sandbox_ws: ws,
            endpoints,
        })
    }

    /// Where `program`, a dep of `target` with a single output file (checked
    /// at `get_def`), is staged in the invocation sandbox at `sandbox`:
    /// under the unpack root the runners give its input
    /// ([`resolve_unpack_root`](hdriver_support::driver_managed::resolve_unpack_root)),
    /// at the file's workspace-relative path.
    #[expect(
        clippy::too_many_arguments,
        reason = "one call site, threading what prepare_invocation resolved"
    )]
    async fn staged_program(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        target: &crate::engine::driver::targetdef::TargetDef,
        inputs: &[hplugin::driver::RunInput],
        program: &Addr,
        sandbox: &std::path::Path,
        ws: &std::path::Path,
    ) -> anyhow::Result<PathBuf> {
        use hplugin::driver::inputartifact::Type;
        use hplugin::driver::targetdef::{InputOrigin, path::Content};
        let dep = target
            .inputs
            .iter()
            .find(|i| i.origin == InputOrigin::Deps && i.r#ref.r#ref == *program)
            .with_context(|| format!("is not one of {addr}'s deps"))?;
        let pdef = Arc::clone(self).get_def(rs.clone(), program).await?;
        let file = match crate::engine::result::program_outputs(
            &pdef.target_def,
            dep.r#ref.output.as_deref(),
        )[..]
        {
            [Content::FilePath(file)] => file,
            _ => anyhow::bail!("does not declare a single output file"),
        };
        let staged = inputs
            .iter()
            .find(|i| i.source_addr == *program && i.artifact.r#type == Type::Dep)
            .context("is not staged in the sandbox (a `runtime = False` dep?)")?;
        Ok(
            hdriver_support::driver_managed::resolve_unpack_root(staged, sandbox, ws)
                .join(file.as_str()),
        )
    }

    /// The checks an invocation makes after its def resolves and before
    /// anything builds, shared by the run and `--prepare`. A mistyped
    /// `--dry-run` or `--endpoint` is the caller's mistake, so it is refused
    /// before the run starts.
    fn check_invocation(
        &self,
        addr: &Addr,
        spec: &crate::engine::EngineTargetSpec,
        entrypoint: crate::engine::driver::targetdef::Entrypoint,
        args: usize,
        overrides: &hplugin::driver::EndpointBinding,
        shell: bool,
    ) -> anyhow::Result<InvocationChecked> {
        // After the def resolves, before any dep builds: a flagless release
        // script must not swallow a mistyped `--dry-run` and run for real.
        if args != 0 && !entrypoint.accepts_args {
            return Err(UndeclaredArgs {
                addr: addr.clone(),
                count: args,
            }
            .into());
        }
        // Before any dep builds: a mistyped `--endpoint` name, or a port two
        // endpoints would share, is the caller's mistake.
        let declared = spec.meta.as_deref().map_or(&[][..], |m| &m.endpoints[..]);
        let endpoints = bind_endpoints(addr, overrides, declared)?;
        // `<pkg>/__invoke/__target_x/` is also where the build sandbox of
        // `//<pkg>/__invoke:x` lives: an invocation must never land in it.
        if addr.name.starts_with(BUILD_SANDBOX_PREFIX) {
            anyhow::bail!(
                "{addr}: an entrypoint's name cannot start with `{BUILD_SANDBOX_PREFIX}` (heph's \
                 build sandboxes use that prefix); rename the target"
            );
        }
        let driver = self
            .drivers_by_name
            .get(&spec.driver)
            .ok_or_else(|| self.driver_not_found(&spec.driver))?
            .clone();
        // Before anything builds or the terminal goes raw. The gate is on the
        // driver that actually spawns: a managed driver with no shell of its own
        // hands `--shell` to the host's exec fallback, which takes a slave
        // whether or not the driver offered it.
        let pty_offered = entrypoint.offers_pty || (shell && !driver.driver.supports_shell());
        if shell && !pty_offered {
            anyhow::bail!(
                "{addr}: `--shell` runs on a PTY, and the driver {} does not offer one; run it \
                 without `--shell`",
                driver.name,
            );
        }
        Ok(InvocationChecked {
            endpoints,
            driver,
            pty_offered,
        })
    }

    /// Build an invocation's closure, as a run needs it: the runtime inputs
    /// for their artifacts (returned, in input order, with the linked def they
    /// were built from), and every other input, then drain the local cache
    /// writes those builds queued.
    async fn build_closure(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        target: &Arc<crate::engine::driver::targetdef::TargetDef>,
    ) -> anyhow::Result<(Vec<hplugin::driver::RunInput>, LinkedTargetDef)> {
        // Held for the closure only: the tool then runs for as long as it likes,
        // and the read locks on its inputs keep them.
        let _resolving = self.resolving(rs).await?;
        // The closure. Expanding the inputs is what refuses an entrypoint
        // among them; linking selects the runtime ones and their outputs.
        let expanded = Arc::clone(self)
            .expanded_inputs_for(rs.clone(), addr)
            .await?;
        let linked = Arc::clone(self)
            .link(rs.clone(), Arc::clone(target))
            .await?;

        // Build everything: the runtime inputs for their artifacts, and every
        // other input (hash-only deps, `${read://…}` producers) because the
        // invocation needs them built, although they are not staged. That
        // includes a `${runtime_read://…}` producer, whose edge is unhashed. A
        // build runs such a producer only on a cache miss, but an invocation is
        // never cached, so it always does.
        let fail_fast = rs.fail_fast();
        let hash_only = expanded.iter().filter(|i| !i.runtime).map(|input| {
            enclose::enclose!((Arc::clone(self) => engine, rs) async move {
                Arc::clone(&engine)
                    .result_addr(
                        rs.clone(),
                        &input.r#ref.r#ref,
                        OutputMatcher::All,
                        &ResultOptions::default(),
                    )
                    .await?;
                // An input with outputs realized its set when it handed them
                // out. One with support files alone did not.
                if !rs.data.realize_sets.is_empty() {
                    let meta = Arc::clone(&engine).meta(rs.clone(), &input.r#ref.r#ref);
                    let set = meta.await?.realize;
                    engine.realize(&rs, &set).await?;
                }
                anyhow::Ok(())
            })
        });
        let (inputs, hash_only) = futures::future::join(
            Arc::clone(self).inputs_result_exec(rs.clone(), &linked.target.addr, &linked.inputs),
            crate::engine::fanout::join_all_failable(hash_only, fail_fast),
        )
        .await;
        let inputs = inputs?;
        hash_only?;

        // The process may exit as soon as the tool does, without the teardown
        // that would otherwise flush what these builds queued. Drain it here,
        // so a cold call leaves its deps cached. This drains the local cache
        // only. The request's other background work, such as remote uploads,
        // can take minutes: it continues beside the tool and is drained once
        // the tool exits, as for any command, so it does not delay the start.
        // Cancellable: a Ctrl-C while a slow write commits ends the run here.
        // Biased: a cancel that landed while a dep build was stuck elsewhere
        // wins over a drain that has just become ready.
        tokio::select! {
            biased;
            () = hcore::hasync::Cancellable::cancelled(rs.ctoken()) => {
                return Err(anyhow::Error::new(hplugin::error::CancelledError))
                    .with_context(|| format!("waiting for {addr}'s deps to be cached"));
            }
            () = self.sqlite_writes.drain_queued_writes() => {}
        }
        Ok((inputs, linked))
    }

    /// Where the entrypoint `addr` runs, and on which environment: `env`, that of
    /// the caller in `cwd`, with the workspace's root as `HEPH_ROOT`. That root has a
    /// name of its own because `$WORKSPACE_ROOT` is the root in the sandbox.
    pub(crate) fn entrypoint_options(
        &self,
        addr: &Addr,
        entrypoint: &Entrypoint,
        cwd: &Path,
        mut env: Vec<(OsString, OsString)>,
    ) -> RunOptions {
        let root = &self.cfg.root;
        env.push((OsString::from("HEPH_ROOT"), root.clone().into_os_string()));
        let options = RunOptions::default().with_base_env(env);
        match entrypoint.workdir {
            Workdir::Caller => options.with_cwd(cwd),
            Workdir::TreeRoot => options.with_cwd(root),
            Workdir::TreePackage => options.with_cwd(match addr.package.as_str() {
                "" => root.clone(),
                pkg => root.join(pkg),
            }),
            Workdir::Sandbox => options,
        }
    }

    /// Everything after resolution. The outer `Err` is heph's; the inner one
    /// is the driver's run.
    async fn invoke_resolved(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        spec: &crate::engine::EngineTargetSpec,
        target: Arc<crate::engine::driver::targetdef::TargetDef>,
        entrypoint: crate::engine::driver::targetdef::Entrypoint,
        req: InvokeRequest,
    ) -> anyhow::Result<anyhow::Result<()>> {
        let addr = &req.addr;
        let InvocationChecked {
            endpoints,
            driver,
            pty_offered,
        } = self.check_invocation(
            addr,
            spec,
            entrypoint,
            req.args.len(),
            &req.endpoints,
            req.shell,
        )?;
        let declared = spec.meta.as_deref().map_or(&[][..], |m| &m.endpoints[..]);

        // A client-named invocation takes its ID before anything builds, so a
        // live holder refuses this run at once. The lock is then held while
        // the sandbox is created and until its tree is gone.
        let parent = invoke_parent(&self.home, addr);
        let id_lock = match &req.invocation {
            None => None,
            Some(id) => {
                let holder = InvocationHolder {
                    pid: Some(std::process::id()),
                    session: req.holder_session.clone(),
                };
                let acquired = hcore::blocking::run({
                    let (parent, id) = (parent.clone(), id.clone());
                    move || IdLock::acquire(&parent, &id, &holder)
                })
                .await;
                match acquired {
                    Ok(lock) => Some((id.clone(), lock)),
                    Err(IdLockError::Held(holder)) => {
                        return Err(InvocationInUse {
                            addr: addr.clone(),
                            invocation: id.clone(),
                            holder_pid: holder.pid,
                            holder_session: holder.session,
                        }
                        .into());
                    }
                    Err(IdLockError::Foreign(e)) => return Err(e.into()),
                    Err(IdLockError::Io(e)) => {
                        return Err(anyhow::Error::new(e).context(format!(
                            "{addr}: take the lock of invocation ID `{id}` under {}",
                            parent.display()
                        )));
                    }
                }
            }
        };

        let (inputs, linked) = self.build_closure(rs, addr, &target).await?;

        // Asked before every run, once its deps (which a notice shows) are
        // built, and before the run takes a scratch slot, a credential, a
        // sandbox or the terminal. As for a build, the wait holds the resolution
        // lock: the notice is read from the store while the question is open.
        if spec.approval.required {
            let _resolving = self.resolving(rs).await?;
            self.gate_approval(rs, spec, &linked)
                .await
                .with_context(|| format!("approval {addr}"))?;
        }

        // An entrypoint reserves nothing (it runs in the caller's terminal, one
        // at a time) and is told the whole cpu capacity, plus what it declared
        // of every other pool.
        let allotment = crate::engine::execute::entrypoint_allotment(
            self.pools.cpu_capacity(),
            &target.demand,
            |pool| self.pools.unit(pool),
        );
        let deferred_refs = self.deferred_refs(&spec.spec, &spec.driver)?;
        let deferred = self
            .resolve_deferred(
                rs,
                &target,
                &deferred_refs,
                hplugin::driver::RuntimeValues {
                    allotment: Some(&allotment),
                    endpoints: &endpoints,
                },
            )
            .await
            .stage(Boundary::ResolveDeferred, addr)?;
        let resolved_scratch = self
            .resolve_scratch(rs, addr, &target.inputs)
            .await
            .stage(Boundary::ResolveScratch, addr)?;
        let credentials = self
            .resolve_credentials(rs, addr, &target.inputs)
            .await
            .stage(Boundary::ResolveCredentials, addr)?;
        // An invocation looks in no remote cache, but may restore a cold
        // scratch from one. This comes before its own credentials, which could
        // lapse while a fetch builds its tools, and before the scratch slots,
        // which one of those tools may need.
        let remote_scratch = self
            .wants_remote_scratch(rs, addr, &target.inputs, false)
            .await;
        self.bootstrap_cache_credentials(rs, addr, remote_scratch)
            .await?;
        // Credentials are acquired before the sandbox exists, as a build's are,
        // and `run_in_sandbox` presents them inside it. An invocation takes no
        // admission (no cpu, no `sandbox` slot), so nothing waits between
        // acquiring and checking. The check finds only material that its source
        // handed back lapsed, or that lapsed while a later credential was
        // acquired. Its failure is the invocation's credentials stage, the top
        // of what the caller prints.
        //
        // They come before the scratch slots, as a build's do: a credential's
        // producer may need the same slot this invocation declares, and
        // acquiring it while holding the slot would wait on itself.
        let (credentials, ()) = self
            .acquire_usable(rs, addr, credentials, || async { anyhow::Ok(()) })
            .await?
            .map_err(|e| anyhow::Error::new(*e))
            .stage(Boundary::Credentials, addr)?;
        let (scratch, _scratch_guards) = self
            .acquire_scratch(rs, addr, &resolved_scratch, false)
            .await
            .stage(Boundary::AcquireScratch, addr)?;

        // Create the invocation's own sandbox exclusively, under its ID's name
        // when the client gave one. Then sweep any sibling a crashed heph left,
        // in the background.
        // Plain paths throughout: an invocation never goes through FUSE.
        // A reclaim waiting on a sweeper stops when the request is cancelled.
        let pending = rs.bg_pending();
        let sandbox = hcore::blocking::run({
            let (parent, pending, ctoken) =
                (parent.clone(), Arc::clone(&pending), rs.ctoken().clone());
            move || match id_lock {
                Some((id, lock)) => {
                    InvokeSandbox::create_named(&parent, &id, lock, Some(pending), &|| {
                        ctoken.is_cancelled()
                    })
                }
                None => InvokeSandbox::create(&parent, Some(pending)),
            }
        })
        .await?;
        #[cfg(any(test, feature = "test-support"))]
        let sandbox = sandbox.with_teardown_hold(self.invocation_teardown_hold.clone());
        crate::engine::sandbox_cleaner::enqueue(
            crate::engine::sandbox_cleaner::Lane::Reclaim,
            format!("sweep invocation sandboxes under {}", parent.display()),
            Box::new(move || {
                crate::engine::invoke_sandbox::sweep(&parent);
                Ok(())
            }),
            pending,
        );

        let mut options = self.entrypoint_options(addr, &entrypoint, &req.cwd, req.env);
        let args = entrypoint.accepts_args.then_some(req.args);
        tracing::debug!(
            addr = %addr,
            args = ?args,
            cwd = ?options.cwd,
            sandbox = %sandbox.dir().display(),
            accepts_args = entrypoint.accepts_args,
            shell = req.shell,
            "invoking",
        );
        let mut foreground = Foreground::new(req.signals, req.dispositions)
            .with_nofile(req.nofile)
            .with_blocked(req.blocked)
            .with_pty_offered(pty_offered);
        if let Some(handover) = req.handover {
            foreground = foreground.with_handover(handover);
        }
        if let Some(on_exit) = req.on_exit {
            foreground = foreground.with_on_exit(on_exit);
        }
        options = options.with_stdio(RunStdio::Inherit(foreground));
        if let Some(args) = args {
            options = options.with_args(args);
        }

        // This target runs again, so its last failure does not describe it.
        // Clear it before the run, as a build's is cleared.
        rs.clear_failure(&self.failure_slots, addr).await;

        // Report what the run bound, once, before the driver runs: on the event
        // stream for the session's record, and to the caller's hook for the
        // lines it prints once its TUI is down.
        let started = InvocationStarted {
            endpoints: bound_endpoints(&endpoints, declared),
            invocation: req.invocation.clone(),
            sandbox: sandbox.dir().to_path_buf(),
        };
        rs.emit(hcore::events::BuildEventKind::InvocationStart {
            addr: addr.format(),
            endpoints: started.endpoints.clone(),
            invocation: started.invocation.as_ref().map(ToString::to_string),
            sandbox: Some(started.sandbox.display().to_string()),
        });
        if let Some(on_start) = req.on_start {
            (on_start.0)(&started);
        }

        let ran = self
            .run_in_sandbox(
                rs,
                addr,
                SandboxLease::invocation(&sandbox),
                SandboxRun {
                    driver,
                    target,
                    inputs,
                    hashin: None,
                    scratch,
                    credentials,
                    deferred,
                    wrapper: req.wrapper,
                    shell: req.shell,
                    options,
                    allotment: Some(allotment),
                    endpoints,
                    // An entrypoint's run is never logged.
                    log: None,
                    stop: None,
                },
            )
            .await;
        // Drop the run's guards (stage holds, slots) before the tree is
        // removed. The response carries nothing else an invocation keeps. What
        // the wrapper did with the terminal is not needed either: an invocation
        // is never logged, so there is no tail to leave out.
        let ran = ran.map(|(r, _terminal)| r.map(drop));
        // What a failed run left for `failure_out` is in the sandbox. Move it
        // into the failure slot before the teardown below removes it.
        let ran = match ran {
            Ok(Err(e)) => Ok(Err(self.keep_failure_out(addr, sandbox.dir(), e).await)),
            other => other,
        };

        // Every exit removes the sandbox, before this returns.
        if let Err(e) = hcore::blocking::run(move || sandbox.teardown()).await {
            tracing::warn!(
                addr = %addr,
                error = %e,
                "could not remove the invocation sandbox; the next invocation or `heph gc` sweeps it",
            );
        }
        ran
    }

    /// Keep a failed invocation's `failure_out` matches in `addr`'s failure
    /// slot, as `out/` and nothing else: an invocation is never logged, so the
    /// slot has no `log.txt` whatever the driver attached.
    ///
    /// The managed layer packed the matches into a tar under `sandbox_dir`
    /// only after a failed process exit, never under `--shell` or a cancel
    /// (`hdriver_support::failure_out::keeps_failure_out`). Parse accepted
    /// `failure_out` only with `workdir = "sandbox"`, where the program wrote
    /// into that sandbox. A run that kept nothing returns `err` untouched. An
    /// error while keeping the matches never hides the run's own failure: it
    /// is one context line.
    async fn keep_failure_out(
        &self,
        addr: &Addr,
        sandbox_dir: &std::path::Path,
        err: anyhow::Error,
    ) -> anyhow::Error {
        if hplugin::error::failure_out_tar(&err).is_none() {
            return err;
        }
        let slot = self
            .failure_slots
            .fill(crate::engine::failure_slot::Fill {
                addr,
                // An invocation has no revision: it is never hashed.
                hashin: "",
                // The plain tree only: an invocation never goes through FUSE.
                roots: vec![sandbox_dir.to_path_buf()],
                err: &err,
                lines: 0,
                material: false,
                fixes: None,
                keep_log: false,
                scrub: Default::default(),
            })
            .await;
        let out_error = slot.out_error.clone();
        let err = err.context(slot);
        match out_error {
            Some(e) => err.context(hplugin::error::FailureOutNotKept(e)),
            None => err,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hint names the flag to change. What the user can do about the
    /// holder follows it, each part after its own separator, when the holder
    /// is known.
    #[test]
    fn invocation_in_use_hint_text() -> anyhow::Result<()> {
        let hint = |pid, session: Option<&str>| -> anyhow::Result<String> {
            Ok(InvocationInUse {
                addr: hmodel::htaddr::parse_addr("//p:t")?,
                invocation: "x".parse()?,
                holder_pid: pid,
                holder_session: session.map(str::to_string),
            }
            .hint()
            .text)
        };
        let base = "pass a different `--invocation <ID>` (a client uses a new one per session)";
        assert_eq!(hint(None, None)?, base);
        assert_eq!(
            hint(Some(7), Some("s"))?,
            format!("{base}, or stop pid 7; see `heph session show s`")
        );
        assert_eq!(
            hint(None, Some("s"))?,
            format!("{base}; see `heph session show s`")
        );
        Ok(())
    }
}
