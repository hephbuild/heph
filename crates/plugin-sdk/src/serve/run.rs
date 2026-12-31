//! Runs a target with the author's driver.

use super::attached;
use super::call::Stop;
use super::runs::CanAsk;
use crate::callback_error::callback_error;
use anyhow::{Context as _, bail, ensure};
use hcore::hartifactcontent::tar::TarPacker;
use hcore::hartifactcontent::{Content, WalkEntry, WalkEntryKind};
use hdriver_support::driver_managed::{
    InputList, ManagedDriver, ManagedRunInput, ManagedRunRequest,
};
use hmodel::htaddr::Addr;
use hplugin::credential::{AnswerHelper, CredentialHelper, check_helper_operation};
use hplugin::driver::targetdef::wants_source_map;
use hplugin::driver::{
    CredentialMount, DeferredValue, InputHash, RunClock, RunClockState, RunDef, RunInput,
    RunRequest, RunResponse, SourceMap, inputartifact,
};
use plugin_abi::convert::run::ask::{
    AskCredential, ask_credential_reply_from_pb, ask_credential_to_pb,
};
use plugin_abi::convert::run::attached::{Event, NextInput, next_input_from_pb};
use plugin_abi::convert::run::source_map::source_map_entry_from_pb;
use plugin_abi::convert::run::{
    Presented, Run, StagedEntries, StagedInput, run_failure_to_pb, run_output_to_pb,
};
use plugin_abi::op::Op;
use plugin_abi::protocol::ops::run;
use plugin_abi::protocol::pb;
use plugin_abi::records::{InputEntry, Records};
use plugin_abi::session::{Pending, Session};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, BufReader, Cursor, Read};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, ReadBuf};

/// `ours` is the handle to heph's end of the run, and `plugin` is the plugin's name. `arms_run_clock`
/// is the value that the driver declared in `create`.
pub(super) async fn run(
    driver: &dyn ManagedDriver,
    arms_run_clock: bool,
    run: Run<'static>,
    ours: run::Handle,
    plugin: Arc<str>,
    stop: Stop,
) -> anyhow::Result<pb::RunReply> {
    let features = stop.cx.terms().features.clone();
    let done = asked(driver, arms_run_clock, run, ours, plugin, stop).await;
    let done = done.and_then(|done| run_output_to_pb(&done));
    Ok(done.unwrap_or_else(|why| run_failure_to_pb(&why, &features)))
}

async fn asked(
    driver: &dyn ManagedDriver,
    arms_run_clock: bool,
    run: Run<'static>,
    ours: run::Handle,
    plugin: Arc<str>,
    stop: Stop,
) -> anyhow::Result<RunResponse> {
    let ours = Arc::new(ours);
    let (options, relay) = match run.options {
        Some(options) => attached::attach(options, &ours)?,
        None => Default::default(),
    };
    let longest = stop.cx.terms().longest_raw;
    let sink = |start| Sink {
        ours: ours.clone(),
        plugin: plugin.clone(),
        longest,
        start,
        sent: Alone::none(),
    };
    let mut stdout = sink(|ours, bytes| Taken::Stdout(ours.stdout(bytes)));
    let mut stderr = sink(|ours, bytes| Taken::Stderr(ours.stderr(bytes)));
    let mut stdin = Stdin {
        ours: ours.clone(),
        plugin: plugin.clone(),
        asked: Alone::none(),
        piece: Cursor::default(),
        ended: false,
    };
    let inputs = managed_all(run.inputs);
    let mut id = run.request_id.unwrap_or_default();
    let _can_ask = CanAsk::of(&mut id, &run.target, &ours);
    let target = RunDef::sent(&run.target);
    let mut request = RunRequest::of(&id, target, run.sandbox_dir.clone());
    request.tree_root_path = run.tree_root_path;
    request.inputs = inputs.iter().map(|input| input.input.clone()).collect();
    request.hashin = run.hashin.as_deref();
    // An attached run gets no streams here: its process uses the caller's own.
    if relay.is_none() {
        request.stdin = Some(&mut stdin);
        request.stdout = Some(&mut stdout);
        request.stderr = Some(&mut stderr);
        // heph makes the log from stdout and stderr.
        request.log_capture = true;
    }
    request.options = options;
    request.scratch = run.scratch;
    let presented = run.credentials.into_iter();
    request.credentials = presented.map(|p| can_ask(p, &ours)).collect();
    let ready = run.templates.into_iter();
    let ready = ready.map(|t| (t.text.clone(), DeferredValue::ready(t.value())));
    request.deferred = ready.collect();
    request.allotment = run.allotment;
    if arms_run_clock {
        request.clock = clock(&ours);
    }
    request.source_map = SourceMap::Sent(run.source_map_file);
    let request = ManagedRunRequest::new(
        request,
        run.sandbox_dir,
        run.sandbox_ws_dir,
        run.sandbox_pkg_dir,
        inputs,
    );
    let done = driver.run(request, &stop);
    let done = match relay {
        Some(relay) => relay.beside(done).await,
        None => done.await,
    };
    // All output must reach heph before the reply does, also when the run failed.
    for sink in [&mut stdout, &mut stderr] {
        if let Err(why) = sink.flush().await {
            tracing::debug!(error = %why, "the end of a run's output did not reach heph");
        }
    }
    let done = done?;
    Ok(RunResponse::default()
        .with_artifacts(done.artifacts)
        .with_host_paths(done.host_paths))
}

/// The credential with the helper that asks heph, where it has one.
fn can_ask(presented: Presented, ours: &Arc<run::Handle>) -> CredentialMount {
    let Presented { mut mount, helper } = presented;
    mount.helper = helper.map(|helper| {
        CredentialHelper::new(Arc::new(AsksHeph {
            ours: Arc::downgrade(ours),
            helper,
        }))
    });
    mount
}

/// The driver may keep it for longer than the run, so it does not hold the run.
struct AsksHeph {
    ours: Weak<run::Handle>,
    helper: String,
}

#[async_trait::async_trait]
impl AnswerHelper for AsksHeph {
    async fn ask(&self, operation: Option<&str>, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        check_helper_operation(operation)?;
        let ours = self.ours.upgrade().context("the run is over")?;
        let asked = ours.ask_credential(ask_credential_to_pb(AskCredential {
            helper: self.helper.clone(),
            operation: operation.map(str::to_owned),
            input: input.to_vec(),
        }));
        let asked = asked.map_err(|absent| anyhow::anyhow!("{absent}"))?;
        Ok(ask_credential_reply_from_pb(asked.await?))
    }
}

/// The clock that tells heph when to time the run. It holds `ours` weakly, because the driver may keep
/// the clock for longer than the run.
fn clock(ours: &Arc<run::Handle>) -> RunClock {
    let ours = Arc::downgrade(ours);
    RunClock::telling(move |state| {
        let event = match state {
            RunClockState::Idle => return,
            RunClockState::Running => Event::ClockStarted,
            RunClockState::Stopped => Event::ClockStopped,
        };
        if let Some(ours) = ours.upgrade() {
            attached::tell(&ours, event);
        }
    })
}

// ---- Output and input ----

/// Holds a pending call in a type that must be [`Sync`], because a call is not. The mutex is never
/// locked: a poll has exclusive access through `&mut`.
struct Alone<T>(Mutex<Option<T>>);

impl<T> Alone<T> {
    fn none() -> Self {
        Self(Mutex::new(None))
    }

    fn get(&mut self) -> &mut Option<T> {
        self.0.get_mut().unwrap_or_else(PoisonError::into_inner)
    }
}

enum Taken {
    Stdout(Pending<run::op::Stdout>),
    Stderr(Pending<run::op::Stderr>),
}

/// Sends the written bytes to heph, one piece at a time. The next piece goes when heph has the one
/// before it.
struct Sink {
    ours: Arc<run::Handle>,
    plugin: Arc<str>,
    longest: usize,
    start: fn(&run::Handle, &[u8]) -> Taken,
    sent: Alone<Taken>,
}

impl Sink {
    fn poll_taken(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let taken = match self.sent.get() {
            None => return Poll::Ready(Ok(())),
            Some(Taken::Stdout(sent)) => ("stdout", ready!(answer(sent, cx)).map(drop)),
            Some(Taken::Stderr(sent)) => ("stderr", ready!(answer(sent, cx)).map(drop)),
        };
        *self.sent.get() = None;
        let (op, taken) = taken;
        Poll::Ready(taken.map_err(|why| failed(op, &self.plugin, why)))
    }
}

fn answer<O: Op<Session>>(
    pending: &mut Pending<O>,
    cx: &mut Context<'_>,
) -> Poll<<Pending<O> as Future>::Output>
where
    Pending<O>: Future + Unpin,
{
    Pin::new(pending).poll(cx)
}

/// The source of an [`io::Error`] skips the error that it wraps, and starts with the source of that
/// error. The added context takes the skipped place, so a caller can still find the type of `why`.
fn failed(op: &str, plugin: &str, why: anyhow::Error) -> io::Error {
    let why = callback_error(op, Some(plugin), why);
    io::Error::other(why.context("a run's streams"))
}

impl AsyncWrite for Sink {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        ready!(self.poll_taken(cx))?;
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let piece = bytes.get(..self.longest).unwrap_or(bytes);
        let taken = (self.start)(&self.ours, piece);
        *self.sent.get() = Some(taken);
        Poll::Ready(Ok(piece.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_taken(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// Asks heph for input only when the driver reads.
struct Stdin {
    ours: Arc<run::Handle>,
    plugin: Arc<str>,
    asked: Alone<Pending<run::op::NextInput>>,
    piece: Cursor<Vec<u8>>,
    ended: bool,
}

impl AsyncRead for Stdin {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        to: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let read = Read::read(&mut self.piece, to.initialize_unfilled())?;
            if read > 0 || self.ended || to.remaining() == 0 {
                to.advance(read);
                return Poll::Ready(Ok(()));
            }
            let this = &mut *self;
            let asked = this.asked.get();
            let next = asked.get_or_insert_with(|| this.ours.next_input(Default::default()));
            let next = ready!(answer(next, cx));
            *asked = None;
            let next = next.and_then(next_input_from_pb);
            match next.map_err(|why| failed("next_input", &self.plugin, why))? {
                NextInput::Stdin(bytes) => self.piece = Cursor::new(bytes),
                NextInput::StdinEnd => self.ended = true,
                NextInput::Signal(_) | NextInput::Continue => {
                    return Poll::Ready(Err(io::Error::other(
                        "a signal for a run that is captured",
                    )));
                }
            }
        }
    }
}

// ---- Inputs ----

/// Maps each file to the target that it came from, by its path below the sandbox's workspace. It covers
/// the inputs with [`SOURCE_MAP_ANNOTATION`](hplugin::driver::targetdef::SOURCE_MAP_ANNOTATION).
///
/// `None` if the driver is linked into heph: such a driver reads the `source_map.json` of the package.
pub fn source_map(run: &RunRequest<'_, '_>) -> anyhow::Result<Option<BTreeMap<PathBuf, Addr>>> {
    let SourceMap::Sent(file) = &run.source_map else {
        return Ok(None);
    };
    let Some(file) = file else {
        let of_def = run.target.inputs().map(|input| input.annotations);
        let of_run = run.inputs.iter().map(|input| &input.annotations);
        // Fail if an input asked for the map: an empty map would say that no target made the files.
        ensure!(
            !of_def.chain(of_run).any(wants_source_map),
            "{} needs to know which target each of its files came from, and heph did not send it. \
             That is a bug in heph",
            run.target.addr
        );
        return Ok(Some(BTreeMap::new()));
    };
    let of = || "reading which target each file came from";
    let file = File::open(file).with_context(of)?;
    let mut map = BTreeMap::new();
    for record in Records::<_, pb::SourceMapEntry>::new(BufReader::new(file)) {
        let entry = record.and_then(source_map_entry_from_pb);
        let (path, from) = entry.with_context(of)?;
        if map.contains_key(&path) {
            bail!("{path:?} is in the source map twice");
        }
        map.insert(path, from);
    }
    Ok(Some(map))
}

/// Converts `inputs` to the form that the driver gets. The `Dep` inputs of one origin share a list of
/// the files of all of them. The members of a group are inputs of one origin, and a driver that wants
/// the files of the group looks only at the first input.
fn managed_all(inputs: Vec<StagedInput>) -> Vec<ManagedRunInput> {
    let mut inputs: Vec<_> = inputs.into_iter().map(managed).collect();
    let is_dep =
        |input: &ManagedRunInput| matches!(input.input.artifact.r#type, inputartifact::Type::Dep);
    let mut by_origin: HashMap<String, Vec<_>> = HashMap::new();
    for input in inputs.iter().filter(|input| is_dep(input)) {
        let has = (
            input.unpack_root.clone(),
            input.input.artifact.content.clone(),
        );
        match by_origin.get_mut(&input.input.origin_id) {
            Some(all) => all.push(has),
            None => {
                by_origin.insert(input.input.origin_id.clone(), vec![has]);
            }
        }
    }
    let lists = by_origin.into_iter();
    let lists: HashMap<_, _> = lists
        .map(|(id, all)| (id, InputList::Contents(all.into())))
        .collect();
    for input in inputs.iter_mut().filter(|input| is_dep(input)) {
        input.list_path = lists.get(&input.input.origin_id).cloned();
    }
    inputs
}

/// Converts one input. [`managed_all`] adds the shared list.
fn managed(input: StagedInput) -> ManagedRunInput {
    let StagedInput {
        r#type,
        origin_id,
        source_addr,
        filters,
        annotations,
        unpack_dir,
        entries,
        hashout,
    } = input;
    let hash = match hashout {
        Some(_) => InputHash::OfContent,
        None => InputHash::NotSent,
    };
    let content = Arc::new(Staged {
        from: source_addr.clone(),
        root: unpack_dir.clone(),
        listed: entries,
        hashout,
    });
    let artifact = inputartifact::InputArtifact::new(r#type, origin_id, content);
    let mut input = RunInput::new(artifact, source_addr);
    input.hash = hash;
    input.filters = filters;
    input.annotations = annotations;
    ManagedRunInput::new(input, unpack_dir)
}

/// The content of an input: the files that heph has put into the sandbox and listed.
struct Staged {
    /// Error messages name this target. They do not name the file that holds heph's list, because it
    /// means nothing to a user.
    from: Addr,
    root: PathBuf,
    listed: StagedEntries,
    /// `None` if heph sent no hash ([`InputHash::NotSent`]).
    hashout: Option<String>,
}

/// The path of a file or a link in the artifact, and the path to read it from.
type Entry = (PathBuf, PathBuf);

impl Staged {
    /// Sorted by path, whatever the order of the records.
    fn entries(&self) -> anyhow::Result<Vec<Entry>> {
        let of = || format!("listing the files of the input from {}", self.from);
        let listed: Box<dyn Iterator<Item = anyhow::Result<InputEntry>>> = match &self.listed {
            StagedEntries::Inline(entries) => Box::new(entries.iter().cloned().map(Ok)),
            StagedEntries::File(file) => {
                let file = File::open(file).context("opening the list that heph wrote of them");
                let records = Records::new(BufReader::new(file.with_context(of)?));
                Box::new(records.map(|record| record.and_then(InputEntry::from_pb)))
            }
        };
        let mut entries = Vec::new();
        for entry in listed {
            let entry = entry.with_context(of)?;
            let path = entry.path.strip_prefix(&self.root);
            let path =
                path.with_context(|| format!("{:?} is not below {:?}", entry.path, self.root))?;
            if entry.kind == pb::EntryKind::Tree {
                tree(path.to_owned(), entry.source, &mut entries).with_context(of)?;
                continue;
            }
            // The root of the input can only be a directory, so a file or a link needs a name.
            let named = path.file_name().is_some();
            ensure!(named, "{:?} is no file of the input", entry.path);
            entries.push((path.to_owned(), entry.source));
        }
        entries.sort_unstable();
        if let Some([(path, _), _]) = entries.array_windows().find(|[a, b]| a.0 == b.0) {
            bail!("{path:?} is listed twice");
        }
        Ok(entries)
    }
}

/// Adds every file and link below the directory `source`, which is `path` in the artifact. A link is
/// part of the input, so it is not followed.
fn tree(path: PathBuf, source: PathBuf, to: &mut Vec<Entry>) -> anyhow::Result<()> {
    let of = || format!("looking at the directory {}", source.display());
    let found = fs::symlink_metadata(&source).with_context(of)?.file_type();
    ensure!(
        found.is_dir(),
        "{} is listed as a directory, and it is {}",
        source.display(),
        if found.is_symlink() {
            "a link"
        } else {
            "a file"
        }
    );
    let mut dirs = vec![(path, source)];
    while let Some((path, source)) = dirs.pop() {
        let of = || format!("reading the directory {}", source.display());
        for found in fs::read_dir(&source).with_context(of)? {
            let found = found.with_context(of)?;
            let entry = (path.join(found.file_name()), found.path());
            let kind = found.file_type().with_context(of)?;
            if kind.is_dir() {
                dirs.push(entry);
                continue;
            }
            // Refuse other kinds, such as a FIFO: opening one could block forever.
            let known = kind.is_file() || kind.is_symlink();
            ensure!(known, "{} is neither a file nor a link", entry.1.display());
            to.push(entry);
        }
    }
    Ok(())
}

fn text(path: &Path) -> anyhow::Result<String> {
    let text = path.to_str();
    Ok(text
        .with_context(|| format!("{path:?} is not UTF-8"))?
        .to_owned())
}

impl Content for Staged {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        let mut packer = TarPacker::new();
        for (path, source) in self.entries()? {
            packer.create_file(text(&source)?, text(&path)?);
        }
        let mut archive = Vec::new();
        packer.pack(&mut archive).context("packing an input")?;
        Ok(Box::new(Cursor::new(archive)))
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        let entries = self.entries()?.into_iter().map(|(path, source)| {
            let of = || format!("reading {}", source.display());
            let found = fs::symlink_metadata(&source).with_context(of)?;
            let kind = if found.file_type().is_symlink() {
                let target = fs::read_link(&source).with_context(of)?;
                WalkEntryKind::Symlink { target }
            } else {
                WalkEntryKind::File {
                    data: Box::new(File::open(&source).with_context(of)?),
                    x: found.permissions().mode() & 0o111 != 0,
                    size: found.len(),
                }
            };
            Ok(WalkEntry { path, kind })
        });
        Ok(Box::new(entries))
    }

    /// Opens none of the files.
    fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        Ok(self.entries()?.into_iter().map(|(path, _)| path).collect())
    }

    fn hashout(&self) -> anyhow::Result<String> {
        let sent = self.hashout.clone();
        sent.with_context(|| format!("heph sent no hash of the content of {}", self.from))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hartifactcontent::tar::TarWalker;
    use plugin_abi::records;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    const FILE: pb::EntryKind = pb::EntryKind::File;
    const SYMLINK: pb::EntryKind = pb::EntryKind::Symlink;
    const TREE: pb::EntryKind = pb::EntryKind::Tree;

    /// Without the map, a file that a target made looks like a file that no target made. So an empty map
    /// is right only if no input asked for one.
    #[test]
    fn a_run_whose_input_asked_for_a_source_map_fails_without_one() {
        use hplugin::driver::targetdef::{
            Input, InputMode, InputOrigin, SOURCE_MAP_ANNOTATION, TargetDef,
        };

        let input = |of: &[(&str, &str)]| Input {
            r#ref: Default::default(),
            mode: InputMode::Standard,
            origin_id: "src".to_owned(),
            annotations: of
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            hashed: true,
            runtime: true,
            origin: InputOrigin::Deps,
            dep_name: String::new(),
        };
        let read = |inputs: Vec<Input>, sent: SourceMap| {
            let def = TargetDef {
                addr: hmodel::htaddr::parse_addr("//a:lists").expect("an address"),
                inputs,
                ..Default::default()
            };
            let id = String::new();
            let mut run = RunRequest::new(&id, &def, "/s");
            run.source_map = sent;
            source_map(&run)
        };
        let asks = || vec![input(&[]), input(&[(SOURCE_MAP_ANNOTATION, "true")])];

        let why = read(asks(), SourceMap::Sent(None)).expect_err("no map");
        assert_eq!(
            why.to_string(),
            "//a:lists needs to know which target each of its files came from, and heph did not send \
             it. That is a bug in heph"
        );
        let silent = vec![input(&[]), input(&[("read_only", "true")])];
        let map = read(silent, SourceMap::Sent(None)).expect("nobody asked");
        assert_eq!(map, Some(BTreeMap::new()));
        let linked = read(asks(), SourceMap::InPackage).expect("a linked driver's");
        assert_eq!(linked, None);
    }

    /// The limit is checked before anything goes to heph: here there is no run that could take it.
    #[test]
    fn an_operation_over_the_limit_is_not_sent_to_heph() {
        use hplugin::credential::HELPER_OPERATION_MAX;

        let ours = Weak::new();
        let helper = "0".to_owned();
        let asks = AsksHeph { ours, helper };
        let ask = |bytes: usize| {
            let word = "s".repeat(bytes);
            let asked = futures::executor::block_on(asks.ask(Some(&word), b""));
            asked.expect_err("no run").to_string()
        };
        assert_eq!(ask(HELPER_OPERATION_MAX), "the run is over");
        assert_eq!(
            ask(HELPER_OPERATION_MAX + 1),
            "the operation of the helper request is over the 256-byte bound"
        );
    }

    /// With two targets for one path, there is no way to choose the right one.
    #[test]
    fn a_source_map_with_a_path_twice_is_refused() {
        use hplugin::driver::targetdef::TargetDef;
        use plugin_abi::convert::run::source_map::source_map_entry_to_pb;

        let addr = |of: &str| hmodel::htaddr::parse_addr(of).expect("an address");
        let def = TargetDef {
            addr: addr("//a:lists"),
            ..Default::default()
        };
        let dir = tempfile::tempdir().expect("a directory");
        let read = |paths: &[&str]| {
            let list = dir.path().join("source_map");
            let mut file = File::create(&list).expect("a file");
            for path in paths {
                let entry = source_map_entry_to_pb(Path::new(path), &addr("//a:made"));
                records::write(&mut file, &entry.expect("a record")).expect("written");
            }
            let id = String::new();
            let mut run = RunRequest::new(&id, &def, "/s");
            run.source_map = SourceMap::Sent(Some(list));
            source_map(&run)
        };
        let made = |path: &str| (PathBuf::from(path), addr("//a:made"));
        assert_eq!(
            read(&["a/x", "a/y"]).expect("each once"),
            Some(BTreeMap::from([made("a/x"), made("a/y")]))
        );
        let why = read(&["a/x", "a/y", "a/x"]).expect_err("one is there twice");
        assert_eq!(why.to_string(), "\"a/x\" is in the source map twice");
    }

    /// A sandbox, `ws`, and beside it `stage`, the directory of the files that heph links into it.
    fn sandbox() -> TempDir {
        let dir = tempfile::tempdir().expect("a directory");
        for made in ["ws", "stage/deep/er", "stage/empty"] {
            fs::create_dir_all(dir.path().join(made)).expect("a directory");
        }
        for (file, text) in [
            ("ws/own", "own"),
            ("stage/a", "A"),
            ("stage/deep/er/b", "B"),
        ] {
            fs::write(dir.path().join(file), text).expect("a file");
        }
        dir
    }

    /// The input that `records` describe, listed in two ways: in the message, and in a file. Each record
    /// has a path and a source below `dir`.
    fn staged(dir: &TempDir, records: &[(&str, &str, pb::EntryKind)]) -> [Staged; 2] {
        let entries = records.iter().map(|(path, source, kind)| InputEntry {
            path: dir.path().join(path),
            source: dir.path().join(source),
            kind: *kind,
        });
        let entries: Vec<_> = entries.collect();
        let list = dir.path().join("entries");
        let mut file = File::create(&list).expect("a file");
        for entry in entries.clone() {
            let entry = entry.into_pb().expect("a record");
            records::write(&mut file, &entry).expect("written");
        }
        [StagedEntries::Inline(entries), StagedEntries::File(list)].map(|listed| Staged {
            from: hmodel::htaddr::parse_addr("//a:dep").expect("an address"),
            root: dir.path().join("ws"),
            listed,
            hashout: None,
        })
    }

    /// Each entry as `<path>=<text>` or `<path>-><target>`, with ` x` after an executable file.
    fn told(entries: impl Iterator<Item = anyhow::Result<WalkEntry>>) -> Vec<String> {
        let told = |WalkEntry { path, kind }| match kind {
            WalkEntryKind::File { mut data, x, .. } => {
                let mut text = String::new();
                data.read_to_string(&mut text).expect("a text");
                format!("{}={text}{}", path.display(), if x { " x" } else { "" })
            }
            WalkEntryKind::Symlink { target } => {
                format!("{}->{}", path.display(), target.display())
            }
        };
        entries
            .map(|entry| told(entry.expect("an entry")))
            .collect()
    }

    /// The entries of the input. Checks that both ways to list it give the same entries.
    fn has(dir: &TempDir, records: &[(&str, &str, pb::EntryKind)]) -> Vec<String> {
        let [inline, file] = staged(dir, records).map(|staged| read(&staged));
        assert_eq!(inline, file);
        inline
    }

    /// The entries of the input. Checks that `walk`, `reader` and `entry_paths` agree.
    fn read(staged: &Staged) -> Vec<String> {
        let walked = told(staged.walk().expect("a walk"));
        let packed = TarWalker::new(staged.reader().expect("an archive")).expect("an archive");
        assert_eq!(told(packed), walked);
        let paths = staged.entry_paths().expect("the paths");
        let paths: Vec<_> = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        let of = |entry: &String| {
            let end = entry.find(['=', '-']).expect("a path");
            entry.split_at(end).0.to_owned()
        };
        assert_eq!(paths, walked.iter().map(of).collect::<Vec<_>>());
        walked
    }

    fn refused(dir: &TempDir, records: &[(&str, &str, pb::EntryKind)]) -> String {
        let [inline, file] = staged(dir, records).map(|staged| {
            let why = staged.entry_paths().expect_err("refused");
            format!("{why:#}").replace(dir.path().to_str().expect("a path"), "")
        });
        assert_eq!(inline, file);
        inline
    }

    /// heph sends a tree entry for a directory that it linked whole, such as a Go toolchain. The
    /// executable bit must be read, or an archive that is made from the input would lose it.
    #[test]
    fn a_tree_is_all_that_its_directory_has() {
        let dir = sandbox();
        symlink("deep", dir.path().join("stage/to_dir")).expect("a link");
        symlink(dir.path().join("stage"), dir.path().join("ws/linked")).expect("a link");
        let program = dir.path().join("stage/deep/er/b");
        fs::set_permissions(program, fs::Permissions::from_mode(0o755)).expect("its mode");
        let below = |at: &str| {
            ["a=A", "deep/er/b=B x", "to_dir->deep"]
                .map(|entry| format!("{at}{entry}"))
                .to_vec()
        };
        // First a link that heph made to a directory, then a directory in the sandbox itself.
        assert_eq!(has(&dir, &[("ws/linked", "stage", TREE)]), below("linked/"));
        fs::rename(dir.path().join("stage"), dir.path().join("ws/moved")).expect("moved");
        assert_eq!(
            has(&dir, &[("ws/moved", "ws/moved", TREE)]),
            below("moved/")
        );
    }

    /// A link that leads out of the input is not followed, so nothing outside the input is read. An
    /// artifact cannot hold such a link, so packing the input into an archive fails.
    #[test]
    fn a_link_out_of_a_tree_is_a_link() {
        let dir = sandbox();
        for to in [dir.path().join("ws"), "../../ws".into(), "gone".into()] {
            let link = dir.path().join("stage/deep/er/out");
            symlink(&to, &link).expect("a link");
            let want = ["d/er/b=B".to_owned(), format!("d/er/out->{}", to.display())];
            for staged in staged(&dir, &[("ws/d", "stage/deep", TREE)]) {
                assert_eq!(told(staged.walk().expect("a walk")), want);
                assert!(staged.reader().is_err(), "{}", to.display());
            }
            fs::remove_file(link).expect("removed");
        }
    }

    #[test]
    fn a_tree_can_be_empty_or_the_whole_input_or_beside_files() {
        let dir = sandbox();
        assert_eq!(has(&dir, &[]), [""; 0]);
        assert_eq!(has(&dir, &[("ws/e", "stage/empty", TREE)]), [""; 0]);
        assert_eq!(has(&dir, &[("ws", "ws", TREE)]), ["own=own"]);
        symlink("own", dir.path().join("ws/link")).expect("a link");
        let records = [
            ("ws/own", "ws/own", FILE),
            ("ws/deep", "stage/deep", TREE),
            ("ws/link", "ws/link", SYMLINK),
        ];
        assert_eq!(has(&dir, &records), ["deep/er/b=B", "link->own", "own=own"]);
    }

    #[test]
    fn a_tree_that_is_no_directory_is_refused() {
        let dir = sandbox();
        symlink("deep", dir.path().join("stage/link")).expect("a link");
        let why = |source| refused(&dir, &[("ws/d", source, TREE)]);
        let of = |why: &str| format!("listing the files of the input from //a:dep: {why}");
        let is_a_file = "/stage/a is listed as a directory, and it is a file";
        assert_eq!(why("stage/a"), of(is_a_file));
        let is_a_link = "/stage/link is listed as a directory, and it is a link";
        assert_eq!(why("stage/link"), of(is_a_link));
        let gone = of("looking at the directory /stage/gone: ");
        assert!(
            why("stage/gone").starts_with(&gone),
            "{}",
            why("stage/gone")
        );
        let _socket = std::os::unix::net::UnixListener::bind(dir.path().join("stage/deep/s"));
        let is_neither = "/stage/deep/s is neither a file nor a link";
        assert_eq!(why("stage/deep"), of(is_neither));
    }

    #[test]
    fn a_path_outside_of_the_sandbox_or_there_twice_is_refused() {
        let dir = sandbox();
        for (path, kind) in [("stage/a", FILE), ("ws2/a", SYMLINK), ("stage", TREE)] {
            let why = refused(&dir, &[(path, "stage/a", kind)]);
            assert!(why.contains("is not below"), "{path}: {why}");
        }
        let why = refused(&dir, &[("ws", "stage/a", FILE)]);
        assert!(why.contains("is no file of the input"), "{why}");
        let own = ("ws/deep/er/b", "stage/a", FILE);
        for other in [own, ("ws/deep", "stage/deep", TREE)] {
            let why = refused(&dir, &[own, other]);
            assert_eq!(why, "\"deep/er/b\" is listed twice");
        }
    }

    /// A dep of a run, whose files are listed in `file`.
    fn input(from: &str, file: PathBuf) -> StagedInput {
        StagedInput {
            r#type: inputartifact::Type::Dep,
            origin_id: "dep".to_owned(),
            source_addr: hmodel::htaddr::parse_addr(from).expect("an address"),
            filters: Vec::new(),
            annotations: Default::default(),
            unpack_dir: "/ws".into(),
            entries: StagedEntries::File(file),
            hashout: None,
        }
    }

    /// An empty hash instead of the error would get into a tag or a key that the driver makes.
    #[test]
    fn a_hash_that_was_not_sent_is_an_error() {
        let of = |hashout: Option<&str>| {
            let staged = input("//a:dep", "/records".into());
            let input = managed(StagedInput {
                hashout: hashout.map(str::to_owned),
                ..staged
            });
            let said = input.input.hashout().expect("whether it was sent");
            let content = input.input.artifact.content.hashout();
            let content = content.map_err(|why| format!("{why:#}"));
            (input.input.hash, said, content)
        };
        let (hash, said, content) = of(None);
        assert!(matches!(hash, InputHash::NotSent), "{hash:?}");
        assert_eq!(said, None);
        let why = "heph sent no hash of the content of //a:dep";
        assert_eq!(content, Err(why.to_owned()));
        let (hash, said, content) = of(Some("abc123"));
        assert!(matches!(hash, InputHash::OfContent), "{hash:?}");
        assert_eq!(said.as_deref(), Some("abc123"));
        assert_eq!(content.as_deref(), Ok("abc123"));
    }

    /// The error for a list that cannot be read names the input of that list, and not the file that
    /// holds it. It names the broken input even if another input of the same origin was asked.
    #[test]
    fn a_broken_list_names_its_input() {
        let dir = tempfile::tempdir().expect("tempdir");
        let whole = dir.path().join("whole-records");
        fs::write(&whole, "").expect("a file");
        let broken = input("//a:broken", dir.path().join("lost-records"));
        let inputs = managed_all(vec![input("//a:whole", whole), broken]);
        let why = inputs.first().expect("an input").listed_paths();
        let why = format!("{:#}", why.expect_err("a list that is not there"));
        assert!(why.starts_with("dep //a:whole: "), "{why}");
        assert!(
            why.contains(
                "the files of the input from //a:broken: opening the list that heph wrote of them: "
            ),
            "{why}"
        );
        assert!(!why.contains("records"), "{why}");
    }
}
