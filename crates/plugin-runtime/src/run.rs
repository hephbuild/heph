//! One run of a target by a plugin's driver.

mod artifacts;
mod credentials;
mod linked;

use self::artifacts::{taken, taken_of_failure};
use self::credentials::Helpers;
use self::linked::Linked;
use crate::attached::{self, Ask, Heard, ask};
use crate::call::{Caller, Stop, Stops, work};
use anyhow::{Context as _, bail, ensure};
use futures::future::{Fuse, FutureExt as _};
use hcore::hartifactcontent::PathFilter;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{
    ManagedRunInput, ManagedRunRequest, ManagedRunResponse, source_map,
};
use hdriver_support::stop::run_blocking;
use hexecrunner::PathPolicy;
use hmodel::htaddr::Addr;
use hplugin::diagnostic::Stage;
use hplugin::driver::targetdef::{TargetDef, wants_source_map};
use hplugin::driver::{DeferredValue, RunClock, RunRequest, TargetAddr};
use hplugin::error::{CancelledError, with_failure_artifacts, with_run_exit};
use plugin_abi::chain::{ChainFrames, chain_frames};
use plugin_abi::convert::credential::present::ResolvedTemplate;
use plugin_abi::convert::run::attached::{Event, NextInput, event_from_pb, next_input_to_pb};
use plugin_abi::convert::run::source_map::source_map_entry_to_pb;
use plugin_abi::convert::run::{
    Ended, Failed, Run, StagedEntries, StagedInput, run_reply_from_pb, run_to_pb,
};
use plugin_abi::convert::runner::{PrepareExec, prepare_exec_from_pb, prepare_exec_reply_to_pb};
use plugin_abi::op::Arrived as _;
use plugin_abi::protocol::features::RUN_ASK_CREDENTIAL;
use plugin_abi::protocol::ops::{driver, run};
use plugin_abi::protocol::pb;
use plugin_abi::records::{self, InputEntry};
use plugin_abi::session::{Cx, Refs};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{self, File, FileType};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

/// How many pieces of output may wait for heph's sinks. Past that, the plugin has to wait.
const WAITING: usize = 16;

/// How many bytes of the standard input go to the plugin at once.
const PIECE: usize = 64 * 1024;

/// Runs the target as the driver behind `handle`, which heph knows as `name`.
pub(crate) async fn run(
    handle: &driver::Handle,
    caller: &Caller,
    name: &str,
    request: ManagedRunRequest<'_, '_>,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<ManagedRunResponse> {
    let ManagedRunRequest {
        mut request,
        sandbox_dir,
        sandbox_ws_dir,
        sandbox_pkg_dir,
        inputs,
    } = request;
    let templates = request.deferred.iter().map(resolved);
    let templates = templates.collect::<anyhow::Result<_>>()?;
    let (options, relay, mut listener) = attached::attach(&mut request.options)?;
    let target = request.target.whole()?;
    let files = files(inputs, target, &sandbox_dir, &sandbox_ws_dir, token);
    let (inputs, source_map_file) = files.await?;

    let (output, mut to_sinks) = mpsc::channel(WAITING);
    let (asks, mut asked) = mpsc::channel(1);
    let (events, mut to_caller) = mpsc::unbounded_channel();
    let mounts = std::mem::take(&mut request.credentials);
    let can_ask = caller.open.line().features().has(&RUN_ASK_CREDENTIAL);
    let (credentials, helpers, goes_on) = Helpers::of(mounts, can_ask, &caller.runtime);
    let ours = Arc::new(Ours {
        helpers,
        output,
        asks,
        events,
        clock: std::mem::take(&mut request.clock),
        runners: Runners::of(&request, name, caller),
        unknown_event: OnceLock::new(),
    });
    let asked_heph = ours.runners.stops.begin();
    let mut refs = Refs::default();
    let served = ours.clone();
    let line = caller.open.line();
    let position = refs.push(line.serve(move |arrived| {
        let event = arrived.is::<run::op::Event>();
        let answer = run::route(&served, arrived);
        if event && answer.is_refused() {
            // It did not decode, so `Ours::event` was not called for it.
            let _known = served.unknown_event.set(());
        }
        answer
    }));
    let addr = &request.target.addr;
    let sent = run_to_pb(Run {
        request_id: Some(request.run_id.to_owned()),
        target: Cow::Borrowed(target),
        run: position,
        hashin: request.hashin.map(str::to_owned),
        tree_root_path: request.tree_root_path,
        sandbox_dir,
        sandbox_ws_dir,
        sandbox_pkg_dir,
        inputs,
        source_map_file,
        scratch: request.scratch,
        credentials,
        templates,
        allotment: request.allotment,
        options,
    })?;

    let pending = handle.run(sent, refs);
    let answered =
        caller.answered_asking(pending, token, Some(&asked_heph), Stage::Run, Some(addr));
    // The sinks are in `idle` while they write nothing, and in `writing` while they do. A write may
    // never end, so the rest of the loop, and above all a cancel, must not wait for it. Output that
    // arrives during a write stays in the channel.
    let mut idle = Some(Sinks {
        stdout: request.stdout.take(),
        stderr: request.stderr.take(),
        failed: None,
        unwritten: 0,
    });
    let mut writing = std::pin::pin!(Fuse::terminated());
    let mut answered = std::pin::pin!(answered);
    let mut feed = std::pin::pin!(async {
        match relay {
            None => feed(request.stdin.take(), &mut asked).await,
            Some(relay) => relay.feed(&mut asked).await,
        }
    });
    let answer = loop {
        tokio::select! {
            biased;
            sinks = &mut writing => idle = Some(sinks),
            Some(piece) = to_sinks.recv(), if idle.is_some() => {
                if let Some(sinks) = idle.take() {
                    writing.set(sinks.take(piece).fuse());
                }
            }
            Some(heard) = to_caller.recv() => listener.hears(heard),
            answer = &mut answered => break answer,
            never = &mut feed => match never {},
        }
    };
    // No credential answers after the run, not even a question that is under way.
    drop(goes_on);
    // Output that the plugin sent without waiting for it is still written. Later output is refused.
    to_sinks.close();
    let mut sinks = match idle {
        Some(sinks) => sinks,
        None => writing.await,
    };
    while let Some(piece) = to_sinks.recv().await {
        sinks = sinks.take(piece).await;
    }
    to_caller.close();
    while let Some(heard) = to_caller.recv().await {
        listener.hears(heard);
    }
    // The program has ended. Only heph's own work is left.
    drop(listener);
    sinks.warn(name, request.run_id);

    let unknown_event = ours.unknown_event.get().is_some();
    // Only the plugin can cause this error, so the message names it.
    let refused = || {
        let who = caller.who();
        format!("{who}: driver `{name}` answered `run` with what heph does not take")
    };
    let features = caller.open.line().features();
    let ended = answer.and_then(|reply| run_reply_from_pb(reply, features).with_context(refused));
    let stopped = token.is_cancelled() || asked_heph.stopped();
    let done = match ended {
        Ok(Ended::Passed(done)) => match ours.runners.failed.get() {
            _ if unknown_event => bail!(UNKNOWN_EVENT),
            None => done,
            // The target's key says that the command ran in the runner, and it did not. So the run
            // may not pass.
            Some(_) if stopped => return Err(CancelledError.into()),
            Some(why) => {
                let why = why.clone().rebuild().context(format!(
                    "driver `{name}` passed, and its command could not run in the target's runner"
                ));
                return Err(caller.failed_as(why, false, Stage::Run, Some(addr)));
            }
        },
        Ok(Ended::Failed(mut failed)) => {
            failed.error = caller.failed_as(failed.error, stopped, Stage::Run, Some(addr));
            failed.artifacts = taken_of_failure(failed.artifacts, target).await;
            return Err(failure(failed, unknown_event));
        }
        // Only an answer that reports a failed run gives the exit of the target's process.
        Err(error) => {
            let failed = Failed {
                error,
                exit: None,
                artifacts: Vec::new(),
            };
            return Err(failure(failed, unknown_event));
        }
    };
    Ok(ManagedRunResponse {
        artifacts: taken(done.artifacts, target, token, refused).await?,
        host_paths: done.host_paths,
    })
}

/// An option that has references, and the value of each reference.
fn resolved((text, value): (&String, &DeferredValue)) -> anyhow::Result<ResolvedTemplate> {
    match value {
        DeferredValue::Ready(value) => ResolvedTemplate::of(text, value),
        DeferredValue::NeedsSandbox { .. } => {
            bail!("the sandbox path in {text:?} was never filled in: a bug in heph")
        }
    }
}

/// The error of a run that failed. The exit that the plugin gave with it becomes the outermost context,
/// so that it takes precedence over any exit in the error itself.
///
/// After an `unknown_event`, the run fails because of that event. The exit of the process then says
/// nothing about the target, so it is left out.
fn failure(failed: Failed, unknown_event: bool) -> anyhow::Error {
    let why = with_failure_artifacts(failed.error, failed.artifacts);
    match unknown_event {
        false => with_run_exit(why, failed.exit),
        true => with_run_exit(why.context(UNKNOWN_EVENT), None),
    }
}

/// The error of a run that sent an event that heph cannot read. The run must fail, because the event may
/// have been one that starts or stops the clock of the timeout.
const UNKNOWN_EVENT: &str = "the driver told of an event in the run that this heph does not know";

// ---- Output and input ----

/// Bytes for one of the sinks. `taken` is signalled once they are written, or once the write failed.
struct Piece {
    stderr: bool,
    bytes: Vec<u8>,
    taken: oneshot::Sender<()>,
}

/// The object that the plugin calls during a run. The sinks are borrowed by the future of [`run`], so
/// that future writes them, not this object.
struct Ours {
    output: mpsc::Sender<Piece>,
    asks: mpsc::Sender<Ask>,
    /// What the caller is told of. The future of [`run`] tells it, so nothing that the caller lent
    /// outlives that future.
    events: mpsc::UnboundedSender<Heard>,
    /// Does nothing if the target has no timeout, or if the driver does not say that it arms the clock.
    clock: RunClock,
    runners: Runners,
    helpers: Helpers,
    /// Set once the plugin has sent an event that heph does not know.
    unknown_event: OnceLock<()>,
}

/// The exec runners that a run may ask for.
struct Runners {
    /// The runtime on which heph works for the plugin.
    on: Handle,
    run_id: String,
    target: Addr,
    driver: String,
    /// `origin_id` and ref of each runner input of the def.
    declared: Vec<(String, TargetAddr)>,
    stops: Stops,
    /// Why the first failed ask failed. If this is set, the run may not pass, whatever the plugin says.
    failed: OnceLock<ChainFrames>,
}

impl Runners {
    fn of(request: &RunRequest<'_, '_>, driver: &str, caller: &Caller) -> Self {
        let runners = request.target.inputs().filter(|input| input.is_runner);
        let declared = runners.map(|input| (input.origin_id.to_owned(), input.r#ref.clone()));
        Self {
            on: caller.runtime.clone(),
            run_id: request.run_id.to_owned(),
            target: request.target.addr.clone(),
            driver: driver.to_owned(),
            declared: declared.collect(),
            stops: Stops::default(),
            failed: OnceLock::new(),
        }
    }

    /// The runner that the plugin asks for. It must be an input of the target, because the engine then
    /// makes sure that the target's key covers it.
    fn named(&self, id: &str) -> anyhow::Result<&TargetAddr> {
        let mut with_id = self.declared.iter().filter(|(has, _)| has == id);
        if let (Some((_, runner)), None) = (with_id.next(), with_id.next()) {
            return Ok(runner);
        }
        let has = self.declared.iter();
        let has: Vec<_> = has.map(|(id, addr)| format!("{id:?} ({addr})")).collect();
        let has = match has.is_empty() {
            true => "it declares no runner".to_owned(),
            false => format!("its runner inputs are {}", has.join(", ")),
        };
        bail!(
            "{}: driver `{}` asked to run in the runner input {id:?}, and {has}. A driver returns the \
             runner from `parse` as one hashed input with the origin `Runner`",
            self.target,
            self.driver
        )
    }

    async fn prepare(
        &self,
        request: pb::PrepareExecRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::PrepareExecReply> {
        let PrepareExec {
            runner_origin_id,
            command,
            tty,
            path_suffix,
            path_fallback,
        } = prepare_exec_from_pb(request)?;
        let path = PathPolicy {
            // The plugin has already put the prefix into the command.
            prefix: Vec::new(),
            suffix: path_suffix,
            fallback: path_fallback,
        };
        let runner = self.named(&runner_origin_id)?.clone();
        let run_id = self.run_id.clone();
        work(&self.on, async move {
            let command =
                hexecrunner::prepare_command(&run_id, &runner, command, &path, tty, &Stop(cx))
                    .await?;
            prepare_exec_reply_to_pb(command)
        })
        .await
    }
}

pub(crate) const OVER: &str = "the run is over";

impl Ours {
    fn output(
        &self,
        stderr: bool,
        bytes: &[u8],
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let (taken, told) = oneshot::channel();
        let output = self.output.clone();
        let piece = Piece {
            stderr,
            bytes: bytes.to_vec(),
            taken,
        };
        async move {
            output.send(piece).await.ok().context(OVER)?;
            told.await.context(OVER)
        }
    }
}

impl run::Run for Ours {
    async fn prepare_exec(
        &self,
        request: pb::PrepareExecRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::PrepareExecReply> {
        let answer = self.runners.prepare(request, cx.clone()).await;
        let answer = self.runners.stops.told(answer, &cx);
        if let Err(why) = &answer {
            // Only the first failure is kept.
            let _known = self.runners.failed.set(chain_frames(why, None));
        }
        answer
    }

    async fn ask_credential(
        &self,
        request: pb::AskCredentialRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::AskCredentialReply> {
        let answer = self.helpers.ask(request, cx.clone()).await;
        self.runners.stops.told(answer, &cx)
    }

    fn stdout(
        self: Arc<Self>,
        data: &[u8],
        _: Cx,
    ) -> impl Future<Output = anyhow::Result<pb::StdoutReply>> + Send + 'static {
        let taken = self.output(false, data);
        async move { taken.await.map(|()| Default::default()) }
    }

    fn stderr(
        self: Arc<Self>,
        data: &[u8],
        _: Cx,
    ) -> impl Future<Output = anyhow::Result<pb::StderrReply>> + Send + 'static {
        let taken = self.output(true, data);
        async move { taken.await.map(|()| Default::default()) }
    }

    fn event(&self, request: pb::EventRequest, _: Cx) {
        let Ok(event) = event_from_pb(request) else {
            // One is enough to fail the run, so it may be set already.
            let _known = self.unknown_event.set(());
            return;
        };
        match event {
            Event::ClockStarted => self.clock.start(),
            Event::ClockStopped => self.clock.stop(),
            Event::Stopped | Event::Exited => {}
        }
        // Nobody receives it once the run is over.
        let _told = self.events.send(Heard::Event(event));
    }

    async fn next_input(
        &self,
        _: pb::NextInputRequest,
        _: Cx,
    ) -> anyhow::Result<pb::NextInputReply> {
        let _told = self.events.send(Heard::Asked);
        next_input_to_pb(ask(&self.asks).await?)
    }
}

type Sink<'io> = Option<&'io mut (dyn AsyncWrite + Send + Sync + Unpin)>;

struct Sinks<'io> {
    stdout: Sink<'io>,
    stderr: Sink<'io>,
    /// The first failure. A sink that failed is still written, because one sink can write to two
    /// places, and the other place may still work.
    failed: Option<(&'static str, io::Error)>,
    unwritten: usize,
}

impl Sinks<'_> {
    /// Writes `piece` and gives the sinks back.
    async fn take(mut self, piece: Piece) -> Self {
        let (stream, sink) = match piece.stderr {
            false => ("stdout", &mut self.stdout),
            true => ("stderr", &mut self.stderr),
        };
        if let Some(sink) = sink {
            let written = match sink.write_all(&piece.bytes).await {
                Ok(()) => sink.flush().await,
                Err(why) => Err(why),
            };
            if let Err(why) = written {
                self.unwritten = self.unwritten.saturating_add(piece.bytes.len());
                self.failed.get_or_insert((stream, why));
            }
        }
        // The send fails if nobody waits for it any more.
        let _told = piece.taken.send(());
        self
    }

    fn warn(self, driver: &str, run_id: &str) {
        if let Some((stream, error)) = self.failed {
            tracing::warn!(
                driver,
                request_id = %run_id,
                stream,
                %error,
                unwritten_bytes = self.unwritten,
                "a plugin run's output did not all reach its sink"
            );
        }
    }
}

/// Answers each ask with the next piece of `stdin`, then once with its end. After that, heph has nothing
/// more for the process of a captured run, so an ask waits for as long as the run lasts.
async fn feed(
    mut stdin: Option<&mut (dyn AsyncRead + Send + Sync + Unpin)>,
    asked: &mut mpsc::Receiver<Ask>,
) -> std::convert::Infallible {
    let mut left = None;
    let mut ended = false;
    while !ended {
        let Some(tell) = asked.recv().await else {
            break;
        };
        let next = match (left.take(), &mut stdin) {
            (Some(next), _) => next,
            (None, None) => Ok(NextInput::StdinEnd),
            (None, Some(stdin)) => {
                let mut bytes = vec![0; PIECE];
                match stdin.read(&mut bytes).await {
                    Ok(0) => Ok(NextInput::StdinEnd),
                    Ok(read) => {
                        bytes.truncate(read);
                        Ok(NextInput::Stdin(bytes))
                    }
                    Err(why) => Err(anyhow::Error::new(why).context("reading standard input")),
                }
            }
        };
        if tell.is_closed() {
            // Nobody waits for this answer any more. Keep the bytes for the next ask.
            left = Some(next);
            continue;
        }
        ended = matches!(next, Ok(NextInput::StdinEnd));
        if let Err(next) = tell.send(next) {
            ended = false;
            left = Some(next);
        }
    }
    std::future::pending().await
}

// ---- Inputs ----

/// The list of an input goes in the message if its paths have at most this many bytes. A longer list
/// goes in a file. To create, write and close a file takes about 40 µs, whatever is in it.
const INLINE: usize = 64 * 1024;

/// The same limit for all inputs of a run together. The size of a message is limited, and the plugin
/// reads all of it.
const INLINE_ALL: usize = 4 * 1024 * 1024;

/// `inputs` as the plugin gets them, each with a list of what it has in the sandbox. Every input is
/// staged before this call, so the listed files stay where they are.
///
/// The second value is the file of the source map, if an input asked for the map. The file is written
/// even if the map is empty, because an input that asked may have no files in the workspace.
async fn files(
    inputs: Vec<ManagedRunInput>,
    target: &TargetDef,
    sandbox_dir: &Path,
    ws: &Path,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<(Vec<StagedInput>, Option<PathBuf>)> {
    let mapped = target.inputs.iter().map(|input| &input.annotations);
    let mapped = mapped
        .chain(inputs.iter().map(|input| &input.input.annotations))
        .any(wants_source_map);
    let ws = ws.to_owned();
    let dir = sandbox_dir.join("entries");
    let list = move |stop: &(dyn Fn() -> bool + Sync)| {
        let mut lists = Lists {
            dir,
            left: INLINE_ALL,
        };
        let mut dirs = HashMap::new();
        let mut staged = Vec::with_capacity(inputs.len());
        for (at, input) in inputs.iter().enumerate() {
            ensure!(!stop(), "the run was cancelled");
            let from = || format!("the input from {}", input.input.source_addr);
            let entries = entries(input, at, &mut lists, &mut dirs).with_context(from)?;
            let input = StagedInput::of(&input.input, input.unpack_root.clone(), entries);
            staged.push(input.with_context(from)?);
        }
        if !mapped {
            return Ok((staged, None));
        }
        ensure!(!stop(), "the run was cancelled");
        let map = source_map(&inputs, &ws)?.into_iter();
        let map = map.map(|(path, a)| source_map_entry_to_pb(&path, a));
        Ok((staged, Some(lists.write("source_map", map)?)))
    };
    run_blocking(token, list).await
}

/// The lists of a run. Most lists have one or two entries, and a run can have a thousand lists.
struct Lists {
    /// The directory of the files. It is created with the first file.
    dir: PathBuf,
    /// How many bytes may still go in the message.
    left: usize,
}

impl Lists {
    /// The list of the input with the index `at`: in the message if it is short, else in a file.
    fn list(
        &mut self,
        at: usize,
        mut entries: impl Iterator<Item = anyhow::Result<InputEntry>>,
    ) -> anyhow::Result<StagedEntries> {
        let most = INLINE.min(self.left);
        let mut short = Vec::new();
        let mut bytes = 0usize;
        while let Some(entry) = entries.next() {
            let entry = entry?;
            for path in [&entry.path, &entry.source] {
                bytes = bytes.saturating_add(path.as_os_str().len());
            }
            short.push(entry);
            if bytes > most {
                let all = short.into_iter().map(Ok).chain(entries);
                let all = all.map(|entry| entry?.into_pb());
                let file = self.write(&format!("input_{at}"), all)?;
                return Ok(StagedEntries::File(file));
            }
        }
        self.left = self.left.saturating_sub(bytes);
        Ok(StagedEntries::Inline(short))
    }

    fn write<M: buffa::Message>(
        &self,
        name: &str,
        all: impl IntoIterator<Item = anyhow::Result<M>>,
    ) -> anyhow::Result<PathBuf> {
        let dir = &self.dir;
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let file = dir.join(name);
        let mut to = File::create(&file).with_context(|| format!("creating {}", file.display()))?;
        let writing = || format!("writing {}", file.display());
        let mut buffer = Vec::new();
        for record in all {
            records::write(&mut buffer, &record?)?;
            if buffer.len() >= PIECE {
                to.write_all(&buffer).with_context(writing)?;
                buffer.clear();
            }
        }
        to.write_all(&buffer).with_context(writing)?;
        Ok(file)
    }
}

/// Lists each file by itself. A directory that heph linked whole is one entry.
fn entries(
    input: &ManagedRunInput,
    at: usize,
    lists: &mut Lists,
    dirs: &mut HashMap<PathBuf, PathBuf>,
) -> anyhow::Result<StagedEntries> {
    let root = &input.unpack_root;
    let mut paths = match linked::entries(input, dirs)? {
        Linked::Whole(entries) => return lists.list(at, entries.into_iter().map(Ok)),
        Linked::ByFile(Some(few)) => few,
        Linked::ByFile(None) => input.input.artifact.content.entry_paths()?,
    };
    let filter = PathFilter::new(&input.input.filters);
    paths.retain(|path| filter.matches(path));
    paths.sort_unstable_by(|a, b| by_bytes(a, b));
    paths.dedup();
    let stage = input.stage.as_deref();
    let entries = paths.iter();
    lists.list(at, entries.map(|path| entry(root, path, stage, dirs)))
}

/// The order of every list, whichever way heph made it. The `Ord` of `Path` is not used, because it
/// compares by component and so puts `a/b` before `a.b`.
fn by_bytes(a: &Path, b: &Path) -> Ordering {
    a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes())
}

/// Where the directory `below`, relative to `root`, really lies, with heph's links on the way to it
/// followed. `dirs` caches the answers for all inputs of the run.
fn dir_source(
    root: &Path,
    below: &Path,
    dirs: &mut HashMap<PathBuf, PathBuf>,
) -> anyhow::Result<PathBuf> {
    let at = root.join(below);
    if let Some(known) = dirs.get(&at) {
        return Ok(known.clone());
    }
    let path = match (below.parent(), below.file_name()) {
        (Some(parent), Some(name)) => dir_source(root, parent, dirs)?.join(name),
        _ => root.to_owned(),
    };
    let source = through(path)?.0;
    dirs.insert(at, source.clone());
    Ok(source)
}

/// The file or link `path` of an input below `root`, and where it lies. `stage` is the input's stage, if
/// the input was linked from one.
fn entry(
    root: &Path,
    path: &Path,
    stage: Option<&Path>,
    dirs: &mut HashMap<PathBuf, PathBuf>,
) -> anyhow::Result<InputEntry> {
    let source = dir_source(root, path.parent().unwrap_or(Path::new("")), dirs)?;
    let name = path.file_name().context("an entry without a name")?;
    let (mut source, mut is) = through(source.join(name))?;
    let at = root.join(path);
    // Another input can have the same file at this path. Or `path` is a link in this input, and another
    // input has files below it.
    if let Some(stage) = stage
        && source.strip_prefix(stage) != Ok(path)
    {
        let own = stage.join(path);
        let staged = kind(&own)?;
        if source != at || staged != is {
            (source, is) = (own, staged);
        }
    }
    ensure!(
        !is.is_dir(),
        "{} is a file or a link of it, and another input has files below it",
        at.display()
    );
    Ok(InputEntry {
        path: at,
        source,
        kind: file_or_link(is),
    })
}

fn file_or_link(is: FileType) -> pb::EntryKind {
    match is.is_symlink() {
        true => pb::EntryKind::Symlink,
        false => pb::EntryKind::File,
    }
}

/// What heph's own link at `path` leads to, or `path` if there is no such link, and the type of what is
/// there. heph's links are absolute, and an input's own links are relative. This fails if what heph's
/// link leads to is gone.
fn through(path: PathBuf) -> anyhow::Result<(PathBuf, FileType)> {
    let is = kind(&path)?;
    if !is.is_symlink() {
        return Ok((path, is));
    }
    let to = fs::read_link(&path).with_context(|| format!("looking at {}", path.display()))?;
    if !to.is_absolute() {
        return Ok((path, is));
    }
    let is = kind(&to)?;
    Ok((to, is))
}

/// The type of what is at `path`. A link is not followed.
fn kind(path: &Path) -> anyhow::Result<FileType> {
    let found = fs::symlink_metadata(path);
    let found = found.with_context(|| format!("looking at {}", path.display()))?;
    Ok(found.file_type())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::error::{CancelledError, Exit, ProcessFailed, is_cancelled, process_exit};
    use plugin_abi::records::Records;
    use std::os::unix::ffi::OsStringExt as _;

    /// `count` entries whose paths have `bytes` bytes together. The `path` of each is not valid UTF-8.
    fn made(count: usize, bytes: usize) -> Vec<InputEntry> {
        let kinds = [
            pb::EntryKind::File,
            pb::EntryKind::Symlink,
            pb::EntryKind::Tree,
        ];
        let mut left = bytes;
        let entries = (0..count).map(|at| {
            let mut path = format!("/s/{at:04}\n").into_bytes();
            path.push(0xff);
            left -= path.len() + 2;
            if at + 1 == count {
                path.resize(path.len() + left, b'x');
            }
            InputEntry {
                path: std::ffi::OsString::from_vec(path).into(),
                source: "/t".into(),
                kind: kinds[at % kinds.len()],
            }
        });
        entries.collect()
    }

    /// The plugin gets the whole list, whatever its length. No file is written for a short list. The
    /// lists of a run together have a limit too.
    #[test]
    fn a_list_goes_in_the_message_up_to_the_limit_and_in_a_file_over_it() {
        for (count, bytes, left, in_file) in [
            (0, 0, INLINE_ALL, false),
            (1, 40, INLINE_ALL, false),
            (300, INLINE, INLINE_ALL, false),
            (300, INLINE + 1, INLINE_ALL, true),
            (3, 100, 100, false),
            (3, 101, 100, true),
            (0, 0, 0, false),
        ] {
            let made = made(count, bytes);
            let temp = tempfile::tempdir().expect("a directory");
            let dir = temp.path().join("entries");
            let mut lists = Lists {
                dir: dir.clone(),
                left,
            };
            let list = lists.list(7, made.clone().into_iter().map(Ok));
            let (got, was_file) = match list.expect("a list") {
                StagedEntries::Inline(all) => {
                    assert_eq!(lists.left, left - bytes);
                    (all, false)
                }
                StagedEntries::File(file) => {
                    let file = io::BufReader::new(File::open(file).expect("a file"));
                    let all = Records::<_, pb::InputEntry>::new(file);
                    let all = all.map(|r| InputEntry::from_pb(r.expect("a record")));
                    (all.collect::<anyhow::Result<_>>().expect("read"), true)
                }
            };
            assert_eq!(
                (was_file, dir.exists()),
                (in_file, in_file),
                "{count} {bytes}"
            );
            assert_eq!(got, made, "{count} {bytes}");
        }
    }

    /// A plugin cannot fill in a sandbox path. Without this check, the run would get the option with the
    /// reference still in it.
    #[test]
    fn an_option_that_heph_has_not_finished_is_refused() {
        let text = "${src://a:b}".to_owned();
        let pending = DeferredValue::NeedsSandbox {
            reads: Default::default(),
            srcs: Default::default(),
        };
        let why = resolved((&text, &pending)).map(drop).expect_err("not yet");
        assert_eq!(
            why.to_string(),
            r#"the sandbox path in "${src://a:b}" was never filled in: a bug in heph"#
        );
    }

    /// The error names the unknown event even if the run failed for another reason. The exit is then not
    /// reported as the target's, and a cancel stays a cancel.
    #[test]
    fn an_event_that_heph_does_not_know_fails_a_run_that_failed() {
        let failed = |error| Failed {
            error,
            exit: Some(Exit::Code(3)),
            artifacts: Vec::new(),
        };
        let exited = || ProcessFailed::new("exit status: 3", Some(Exit::Code(3))).into();
        let own = failure(failed(exited()), false);
        assert_eq!(process_exit(&own), Some(Exit::Code(3)));
        let why = failure(failed(exited()), true);
        assert_eq!(process_exit(&why), None);
        assert_eq!(
            hcore::hmemoizer::chain_message(&why),
            "the driver told of an event in the run that this heph does not know: \
             process exited with status 3"
        );
        let stopped = failure(failed(CancelledError.into()), true);
        assert!(is_cancelled(&stopped));
    }
}
