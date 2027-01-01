//! A plugin with one provider, whose targets each show something else. `tests/library.rs` loads it.
//!
//! What it does without being asked, the tests see in the file that a target's `file` arg names.
#![expect(
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "the tests are about what becomes of a plugin's panic"
)]

mod cache;
mod declares;
mod defines;
mod driver;
mod enters;
mod hosts;
mod makes;
mod presenter;
mod run;
mod runner;
mod says;
mod source;
mod takes;

// What `#[derive(Spec)]` writes names both at the root of the crate.
use hcore::htvalue;
use hplugin::htspec;

use anyhow::Context as _;
use futures::future::BoxFuture;
use hcore::events::{BuildEvent, BuildEventKind};
use hcore::hartifactcontent::tar::TarWalker;
use hcore::hartifactcontent::{WalkEntry, WalkEntryKind};
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hmodel::htaddr::{Addr, parse_addr};
use hmodel::htmatcher::Matcher;
use hplugin::credential::{
    AcceptedField, CredentialPresenter, EnvName, PresentRequest, PresenterDecl, Rendered,
};
use hplugin::diagnostic::{Diagnostic, Stage};
use hplugin::error::{CancelledError, CycleError, Exit, ProcessFailed};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, FunctionCaller, PluginFn, PluginFnDef};
use hplugin::hook::Hook;
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse, Provider,
    ProviderExecutor, TargetSpec,
};
use hproc::process_supervisor::tracker;
use plugin_sdk::{Assets, CreateCx, Plugin, PluginDef, PluginTree, heph};
use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

plugin_sdk::export!(PluginDef::new(build).says(says::edit));

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    if let Some(plugin) = declares::plugin(&cx.name) {
        return Ok(plugin);
    }
    match &*cx.name {
        "fails" => {
            tracing::error!(tried = "all", "it is about to fail");
            anyhow::bail!("no such option")
        }
        "panics" => panic!("a panic in create"),
        "leaves_and_fails" => {
            let file = cx.options.get("file").and_then(|file| file.as_str());
            leaves_one(Last(file.context("no file")?.into(), "ended"))?;
            anyhow::bail!("it has left one")
        }
        "gives_up" => Err(CancelledError.into()),
        "defines" => Ok(Plugin::new().driver(Arc::new(defines::Defines))),
        "drives" => Ok(Plugin::new().driver(Arc::new(driver::Reads))),
        "makes" => Ok(Plugin::new()
            .driver(makes("makes", false))
            .driver(makes("clocked", true))
            .driver(Arc::new(takes::Takes))
            .driver(Arc::new(enters::Enters))),
        "hooks" => {
            let file = cx.options.get("file").and_then(|file| file.as_str());
            let file = PathBuf::from(file.context("no file")?);
            Ok(Plugin::new().hook(Arc::new(Tells(Last(file, "gone\n")))))
        }
        "runs_elsewhere" => Ok(Plugin::new()
            .runner(Arc::new(runner::Elsewhere::default()))
            .driver(makes("asks", false))),
        "presents" => Ok(Plugin::new().presenter(Arc::new(Presents))),
        "acts" => {
            let acts = presenter::Acts::new(cx.functions.clone());
            Ok(Plugin::new().presenter(Arc::new(acts)))
        }
        "listens" => Ok(Plugin::new().presenter(Arc::new(presenter::Listens))),
        "caches" => Ok(Plugin::new().cache_backend(Arc::new(cache::Caches {
            accepts: vec!["token".to_owned()],
        }))),
        "open_caches" => Ok(Plugin::new().cache_backend(Arc::new(cache::Caches {
            accepts: Vec::new(),
        }))),
        "reads_an_asset" => {
            let tree = futures::executor::block_on(cx.assets.asset("tool"))?;
            let mut targets = targets(&cx)?;
            Arc::get_mut(&mut targets).context("one")?.built_from = shown(&tree)?;
            Ok(Plugin::new().provider(targets))
        }
        "obtains" | "signs_in" => {
            let does = source::Does::new(&*cx.name == "signs_in");
            Ok(Plugin::new().source(Arc::new(does)))
        }
        "asks_what_heph_has" => {
            let asked = [
                heph::ARTIFACT_LOCAL_PATH,
                heph::FAILURE_LOG_ID,
                heph::LISTED_HAS_COPY,
                heph::PLUGIN_ASSETS,
                heph::RUN_ATTACHED,
            ];
            let has = asked.map(|it| format!("{}: {}", it.name(), cx.heph.has(it)));
            let mut targets = targets(&cx)?;
            let built_from = format!("{}, {:?}", has.join(", "), cx.heph);
            Arc::get_mut(&mut targets).context("one")?.built_from = built_from;
            Ok(Plugin::new().provider(targets))
        }
        "misnames" => Ok(Plugin::new().provider(named(&cx, "Targets")?)),
        // By leaving its name out, and by the plugin's own.
        "names_one_twice" => Ok(Plugin::new()
            .provider(named(&cx, "")?)
            .provider(named(&cx, "names_one_twice")?)),
        "provides_twice" => Ok(Plugin::new()
            .provider(targets(&cx)?)
            .provider(named(&cx, "")?)),
        "hosts" => Ok(with_functions(&cx)?.adapter(Arc::new(hosts::Here))),
        _ => with_functions(&cx),
    }
}

fn with_functions(cx: &CreateCx) -> anyhow::Result<Plugin> {
    let plugin = Plugin::new().provider(targets(cx)?);
    let functions = functions(&cx.functions).into_iter();
    Ok(functions.fold(plugin, Plugin::function))
}

fn functions(functions: &Arc<dyn FunctionCaller>) -> Vec<PluginFnDef> {
    let function = |name: &str, what| PluginFnDef {
        name: name.to_owned(),
        signature: FnSignature {
            positional: Vec::new(),
            named: Vec::new(),
            variadic: Some(Param::required("rest", ParamType::String)),
            returns: ParamType::String,
        },
        doc: String::new(),
        func: Arc::new(Function(what, functions.clone())),
    };
    let echoes = PluginFnDef {
        signature: FnSignature {
            positional: vec![Param::required("number", ParamType::Int)],
            named: Vec::new(),
            variadic: None,
            returns: ParamType::Int,
        },
        ..function("echoes", What::Echoes)
    };
    vec![
        function("relays", What::Relays),
        function("fails", What::Fails),
        function("panics", What::Panics),
        function("waits", What::Waits),
        function("gives_up", What::GivesUp),
        echoes,
    ]
}

/// What a function does.
#[derive(Clone, Copy)]
enum What {
    /// Calls the function that its arguments name, by plugin and name, and passes all of it on.
    Relays,
    Fails,
    Panics,
    /// Sleeps by tokio's timer, calls `x.begun` and then never answers. When it is dropped it writes to the
    /// file it was given.
    Waits,
    /// Calls `x.begun` and lets go of it, by [`gives_up`] in the directory that it was given.
    GivesUp,
    /// Returns its argument.
    Echoes,
}

struct Function(What, Arc<dyn FunctionCaller>);

#[async_trait::async_trait]
impl PluginFn for Function {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let arg = |at: usize| match args.positional.get(at) {
            Some(Value::String(text)) => Ok(text.clone()),
            _ => anyhow::bail!("argument {at} is no text"),
        };
        match self.0 {
            What::Relays => {
                let mut all = FnOutcome::from(Value::Null());
                let (plugin, name) = (arg(0)?, arg(1)?);
                let inner = self.1.call(&plugin, &name, ctx, FnArgs::default()).await?;
                let value = all.absorb(inner);
                all.set_value(value);
                Ok(all)
            }
            What::Echoes => {
                let number = args.positional.into_iter().next();
                Ok(number.context("no argument")?.into())
            }
            What::Fails => {
                let said = Diagnostic::new(Stage::Run, "bad argument");
                Err(anyhow::Error::new(said).context("reading the arguments"))
            }
            What::Panics => panic!("a panic in a function"),
            What::Waits => {
                let _last = Last(arg(0)?.into(), "end");
                tokio::time::sleep(Duration::from_millis(1)).await;
                let _outcome = self.1.call("x", "begun", ctx, FnArgs::default()).await?;
                std::future::pending().await
            }
            What::GivesUp => {
                let calls = self.1.call("x", "begun", ctx, FnArgs::default());
                let gave_up = async { calls.await.map(drop) };
                let gave_up = gives_up(Path::new(&arg(0)?), gave_up).await?;
                Ok(Value::String(gave_up.to_owned()).into())
            }
        }
    }
}

/// Presents the field `token` as the variable `TOKEN` and as the file `token`.
struct Presents;

#[async_trait::async_trait]
impl CredentialPresenter for Presents {
    fn name(&self) -> &str {
        "token"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: vec![EnvName::Exact("TOKEN".to_owned())],
            files: vec!["token".to_owned()],
            accepts: vec![AcceptedField {
                name: "token".to_owned(),
                spellings: vec!["token".to_owned()],
                required: true,
                hint: None,
            }],
            ..Default::default()
        }
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        // As if at another stage: heph knows better.
        let none = || Diagnostic::new(Stage::Eval, "no token");
        let token = req.material.fields.get("token").ok_or_else(none)?;
        Ok(Rendered {
            env: [("TOKEN".to_owned(), token.clone())].into(),
            files: [("token".to_owned(), token.clone().into_bytes())].into(),
            ..Default::default()
        })
    }
}

fn makes(name: &'static str, clocked: bool) -> Arc<makes::Makes> {
    Arc::new(makes::Makes { name, clocked })
}

fn targets(cx: &CreateCx) -> anyhow::Result<Arc<Targets>> {
    named(cx, "targets")
}

fn named(cx: &CreateCx, name: &'static str) -> anyhow::Result<Arc<Targets>> {
    Ok(Arc::new(Targets {
        name,
        built_from: built_from(cx)?,
        runs: cx
            .options
            .get("file")
            .and_then(|file| Some(file.as_str()?.to_owned())),
        lasts: Mutex::default(),
        kept: Mutex::default(),
        assets: Some(cx.assets.clone()),
    }))
}

/// Its kind, and each file with what is in it.
fn shown(tree: &PluginTree) -> anyhow::Result<String> {
    let mut shown = vec![format!("a file: {}", tree.is_file())];
    for path in tree.files() {
        let digest = tree.digest(path)?;
        let (sum, content) = (digest.sha256, tree.read(path)?);
        let (sum, _) = sum.split_at_checked(8).context("a checksum")?;
        let content = String::from_utf8(content)?;
        shown.push(format!("{path} {sum} {} {content}", digest.executable));
    }
    Ok(shown.join("\n"))
}

/// Each with its path, and the length and sum of what is in it.
fn entries(walk: impl Iterator<Item = anyhow::Result<WalkEntry>>) -> anyhow::Result<Vec<String>> {
    let shown = walk.map(|entry| {
        let entry = entry?;
        let path = entry.path.display();
        Ok(match entry.kind {
            WalkEntryKind::File { mut data, x, .. } => {
                let mut bytes = Vec::new();
                data.read_to_end(&mut bytes)?;
                let sum: usize = bytes.iter().map(|&byte| usize::from(byte)).sum();
                format!("{path} {x} {} {sum}", bytes.len())
            }
            WalkEntryKind::Symlink { target } => format!("{path} -> {}", target.display()),
        })
    });
    shown.collect()
}

/// A hook that writes to its file, a line each: the target of a hit in the local cache, any other event
/// as JSON, `closed`, `drained`, and `gone` when it is dropped.
struct Tells(Last);

impl Tells {
    fn tell(&self, line: &str) {
        write(&self.0.0, &format!("{line}\n"));
    }
}

impl Hook for Tells {
    fn name(&self) -> String {
        "tells".to_owned()
    }

    fn on_event(&self, event: &BuildEvent) {
        let all = || serde_json::json!(event).to_string();
        let addr = match &event.kind {
            BuildEventKind::LocalCacheHit { addr } => addr,
            // One that was stopped, and what for.
            BuildEventKind::ResultEnd {
                addr,
                upstream_of,
                cancelled: true,
                duplicate: false,
                ..
            } => {
                let addr = addr.format();
                let of = upstream_of.as_deref().unwrap_or("itself");
                return self.tell(&format!("stopped {addr} for {of}: {}", all()));
            }
            _ => return self.tell(&all()),
        };
        self.tell(addr);
        match addr.as_str() {
            "//a:panics" => panic!("a panic in a hook"),
            // Until the test has made the file beside its own.
            "//a:blocks" => {
                while !self.0.0.with_extension("go").exists() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            _ => {}
        }
    }

    fn on_close(&self) {
        self.tell("closed");
    }

    fn drain(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.tell("drained");
        })
    }
}

/// All that heph gave it, as YAML.
fn built_from(cx: &CreateCx) -> anyhow::Result<String> {
    let given = serde_yaml::to_value((
        &cx.options,
        &cx.workspace_root,
        &cx.state_dir,
        // heph has made it.
        cx.state_dir.is_dir(),
        &cx.walk_ignore.dirs,
        &cx.walk_ignore.dir_prefixes,
        &cx.walk_ignore.globs,
    ));
    Ok(serde_yaml::to_string(&given?)?)
}

/// Lets go of a question once the file `asked` is in `dir`, and goes on once the file `over` is.
async fn gives_up(
    dir: &Path,
    asks: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<&'static str> {
    let is_there = async |name| {
        while !dir.join(name).exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        answer = asks => {
            answer?;
            anyhow::bail!("it has an answer")
        }
        () = is_there("asked") => {}
    }
    is_there("over").await;
    Ok("gave up")
}

/// Appends to its file once more when it is dropped.
struct Last(PathBuf, &'static str);

impl Drop for Last {
    fn drop(&mut self) {
        write(&self.0, self.1);
    }
}

#[expect(clippy::expect_used, reason = "the test's own file")]
fn write(file: &Path, text: &str) {
    let opened = std::fs::File::options().append(true).open(file);
    let mut opened = opened.expect("the test's file");
    opened.write_all(text.as_bytes()).expect("the test's file");
}

/// Has a call go on after heph has let go of it. An author can't keep what heph only lends it, and a
/// call that is dropped ends at its next `await`: this one stays in its poll until the test has made the
/// file beside its own. Then it writes what `ask` hears, as JSON.
fn after_it(file: &Path, ask: impl FnOnce() -> Vec<String>) {
    write(file, "begun\n");
    while !file.with_extension("over").exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
    write(file, &format!("{}\n", serde_json::json!(ask())));
}

/// What `asked` answers, waiting for it in this very poll.
fn heard<T: std::fmt::Debug>(asked: impl Future<Output = anyhow::Result<T>>) -> String {
    match futures::executor::block_on(asked) {
        Ok(answer) => format!("answered: {answer:?}"),
        Err(why) => format!("refused: {why:#}"),
    }
}

/// Starts a process that ends, and reports it.
fn runs_one() -> anyhow::Result<i32> {
    let mut child = Command::new("/bin/sleep").arg("0").spawn()?;
    let pid = i32::try_from(child.id())?;
    tracker().track(pid)?;
    child.wait()?;
    tracker().untrack(pid)?;
    Ok(pid)
}

/// Starts one that does not end by itself, and drops `last` once it has ended.
fn leaves_one(last: Last) -> anyhow::Result<i32> {
    let mut child = Command::new("/bin/sleep")
        .arg("1000")
        .process_group(0)
        .spawn()?;
    let pid = i32::try_from(child.id())?;
    tracker().track(pid)?;
    std::thread::spawn(move || {
        let _last = last;
        child.wait()?;
        tracker().untrack(pid)
    });
    Ok(pid)
}

struct Targets {
    name: &'static str,
    built_from: String,
    /// The plugin's option `file`, in which an engine's runs are noted.
    runs: Option<String>,
    lasts: Mutex<Vec<Last>>,
    /// What the call that was told to keep it had to ask heph with.
    kept: Mutex<Option<Arc<dyn ProviderExecutor>>>,
    /// A guest has none.
    assets: Option<Assets>,
}

impl Targets {
    fn of_a_guest() -> Self {
        Self {
            name: "targets",
            built_from: String::new(),
            runs: None,
            lasts: Mutex::default(),
            kept: Mutex::default(),
            assets: None,
        }
    }

    fn assets(&self) -> anyhow::Result<&Assets> {
        self.assets.as_ref().context("a guest reads no assets")
    }

    /// By the target's name.
    async fn found(
        &self,
        request: &GetRequest,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<Option<String>> {
        let addr = &request.addr;
        let arg = |name: &str| {
            let arg = addr.args.get(name);
            arg.map(String::as_str)
                .with_context(|| format!("no {name}"))
        };
        let file = || anyhow::Ok(PathBuf::from(arg("file")?));
        match addr.name.as_str() {
            // The thread it runs on.
            "thread" => {
                let thread = std::thread::current();
                Ok(Some(thread.name().unwrap_or_default().to_owned()))
            }
            "built_from" => Ok(Some(self.built_from.clone())),
            // What it was compiled from: `tests/library.rs` notices a stale library by it.
            "source" => Ok(Some(include_str!("plugin.rs").to_owned())),
            // Tells heph that it has begun, and does nothing more.
            "begins" => {
                request.executor.note_dep(&parse_addr("//a:begun")?).await?;
                std::future::pending().await
            }
            "waits" => {
                request.executor.note_dep(&parse_addr("//a:begun")?).await?;
                token.cancelled().await;
                anyhow::bail!("stopped, timed out: {}", token.timed_out())
            }
            // Writes until it is dropped.
            "ticks" => {
                let _last = Last(file()?, "end");
                loop {
                    write(&file()?, ".");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            // Leaves a task behind, which writes what ends it: the call's token, or the file `end` beside
            // its own.
            "leaves_a_task" => {
                let (file, token) = (file()?, token.clone_arc());
                tokio::spawn(async move {
                    let told = async {
                        while !file.with_file_name("end").exists() {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                    };
                    let ended = tokio::select! {
                        biased;
                        () = token.cancelled() => "stopped",
                        () = told => "told",
                    };
                    write(&file, ended);
                });
                if arg("then")? == "answers" {
                    return Ok(Some("left".to_owned()));
                }
                request.executor.note_dep(&parse_addr("//a:begun")?).await?;
                std::future::pending().await
            }
            // Keeps what it asks heph with, and asks with what an earlier call has kept.
            "keeps_executor" => {
                let kept = Some(request.executor.clone());
                *self.kept.lock().unwrap_or_else(PoisonError::into_inner) = kept;
                if arg("then")? == "answers" {
                    return Ok(Some("kept".to_owned()));
                }
                request.executor.note_dep(&parse_addr("//a:begun")?).await?;
                std::future::pending().await
            }
            "asks_kept" => {
                let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
                let kept = kept.clone().context("it has kept none")?;
                Ok(Some(heard(kept.note_dep(&parse_addr("//a:late")?))))
            }
            // The provider itself writes when it goes.
            "stays" => {
                let lasts = self.lasts.lock();
                let mut lasts = lasts.unwrap_or_else(PoisonError::into_inner);
                lasts.push(Last(file()?, "gone"));
                Ok(Some("stays".to_owned()))
            }
            "logs" => {
                let span = tracing::info_span!("fetch", url = "a url");
                span.in_scope(|| {
                    tracing::debug!(key = "a secret\nof two lines", n = 3, "with fields");
                    tracing::debug!(target: "quiet", "nobody asked for it");
                    tracing::warn!(target: "quiet", "a warning");
                });
                Ok(Some("logs".to_owned()))
            }
            // heph's filter has `prefix` at `warn` and `prefix::long` at `debug`.
            "logs_by_prefix" => {
                tracing::info!(target: "prefix::other", "stays");
                tracing::warn!(target: "prefix::other", "goes");
                tracing::trace!(target: "prefix::long::it", "stays");
                tracing::debug!(target: "prefix::long::it", "goes");
                log::info!(target: "prefix::by_log", "stays");
                log::warn!(target: "prefix::by_log", "goes");
                log::trace!(target: "prefix::long::by_log", "stays");
                log::debug!(target: "prefix::long::by_log", "goes");
                Ok(Some("logs".to_owned()))
            }
            // Logs the text of its arg.
            "says" => {
                tracing::info!("{}", arg("of")?);
                Ok(Some("said".to_owned()))
            }
            "says_one_line" => {
                tracing::info!(target: "one_line", n = 1, "a line");
                Ok(Some("one".to_owned()))
            }
            // Starts a process that does not end by itself, and writes when it has ended. The second
            // does so from a thread of its own, where nothing says which call it works for.
            leaves @ ("leaves" | "leaves_from_a_thread") => {
                let last = Last(file()?, "ended");
                let start = move || leaves_one(last);
                let pid = if leaves == "leaves" {
                    start()?
                } else {
                    let thread = std::thread::spawn(start).join();
                    thread.map_err(|_panic| anyhow::anyhow!("the thread panicked"))??
                };
                Ok(Some(pid.to_string()))
            }
            // Starts one that ends.
            "runs" => Ok(Some(runs_one()?.to_string())),
            // Names a process that it did not start.
            "names" => {
                tracker().track(arg("pid")?.parse()?)?;
                Ok(Some("named".to_owned()))
            }
            "panics" => panic!("a panic in get"),
            "fails" => Err(anyhow::anyhow!("no such file").context("reading the target")),
            // With each error that heph knows by its type. This one says what it may not say.
            "is_diagnosed" => {
                let mut said = Diagnostic::new(Stage::Run, "bad name");
                said.plugin = Some("another".to_owned());
                Err(anyhow::Error::new(said).context("reading the target"))
            }
            "exits" => {
                let exited = ProcessFailed::new("exit status: 3", Some(Exit::Code(3)));
                Err(anyhow::Error::new(exited).context("listing"))
            }
            "is_in_a_cycle" => Err(CycleError { path: Vec::new() }.into()),
            "stops" => {
                request.executor.note_dep(&parse_addr("//a:begun")?).await?;
                token.cancelled().await;
                Err(anyhow::Error::new(CancelledError).context("listing"))
            }
            // Nobody asked it to.
            "gives_up" => Err(anyhow::Error::new(CancelledError).context("giving up")),
            // All that is in the outputs of another target, each read as often as it can be.
            "reads" => {
                let result = request.executor.result(&parse_addr("//a:asked")?).await?;
                let all = result.artifacts.iter().chain(&result.support_artifacts);
                let mut read = Vec::new();
                for (content, meta) in all.zip(result.artifacts_meta.iter()) {
                    let size = content.byte_size().map(|size| size.to_string());
                    let files = entries(content.walk()?)?;
                    let again = entries(content.walk()?)?;
                    anyhow::ensure!(again == files, "read again it has {again:?}");
                    let mut files = [vec![size.unwrap_or_default()], files].concat();
                    if let Some(mut whole) = content.seekable_reader()? {
                        whole.seek(SeekFrom::End(-1))?;
                        whole.read_exact(&mut [0])?;
                        whole.rewind()?;
                        files.push("and seekable".to_owned());
                        files.extend(entries(TarWalker::new(whole)?)?);
                    }
                    read.push(format!("{meta:?} {}", files.join(", ")));
                }
                Ok(Some(read.join("\n")))
            }
            // The same, read once in whichever way heph allows. That is noted where the runs are, and
            // not said.
            "reads_quietly" => {
                let runs = Path::new(self.runs.as_deref().context("no file")?);
                let result = request.executor.result(&parse_addr("//a:asked")?).await?;
                let mut read = Vec::new();
                for content in &result.artifacts {
                    let files = if let Some(whole) = content.seekable_reader()? {
                        write(runs, "by_path ");
                        entries(TarWalker::new(whole)?)?
                    } else {
                        write(runs, "by_pieces ");
                        entries(content.walk()?)?
                    };
                    read.push(files.join(", "));
                }
                Ok(Some(read.join("\n")))
            }
            // One reader, to its end and once more. Says how much there was.
            "reads_past_the_end" => {
                let result = request.executor.result(&parse_addr("//a:asked")?).await?;
                let mut reader = result.artifacts.first().context("an artifact")?.reader()?;
                let mut read = Vec::new();
                let length = reader.read_to_end(&mut read)?;
                let more = reader.read_to_end(&mut read)?;
                Ok(Some(format!("{length}, and {more}")))
            }
            // Its worker keeps what it has just spawned for itself, until the worker waits in a way that
            // the runtime knows of.
            "reads_beside_a_task" => {
                let result = request.executor.result(&parse_addr("//a:asked")?).await?;
                let content = result.artifacts.first().context("an artifact")?;
                let (executor, ran) = (request.executor.clone(), parse_addr("//a:ran")?);
                let beside = tokio::spawn(async move { executor.note_dep(&ran).await });
                let files = entries(content.walk()?)?;
                beside.await??;
                Ok(Some(files.join(", ")))
            }
            // Asks twice, whatever it hears, and then fails for something of its own.
            after @ ("fails_after" | "gives_up_after") => {
                for asked in ["//a:asked", "//a:asked_too"] {
                    let _heard = request.executor.result(&parse_addr(asked)?).await;
                }
                match after {
                    "fails_after" => anyhow::bail!("no such file"),
                    _ => Err(CancelledError.into()),
                }
            }
            // Keeps an artifact for as long as the call.
            "holds" => {
                let _result = request.executor.result(&parse_addr("//a:asked")?).await?;
                request.executor.note_dep(&parse_addr("//a:holds")?).await?;
                std::future::pending().await
            }
            // Keeps nothing of one but a reader, on a thread of its own, until it is to stop.
            "holds_a_reader" => {
                let result = request.executor.result(&parse_addr("//a:asked")?).await?;
                let (begun, begins) = tokio::sync::oneshot::channel();
                let (stop, stops) = std::sync::mpsc::channel::<()>();
                let reads = std::thread::spawn(move || {
                    let content = result.artifacts.first().context("an artifact")?.clone();
                    drop(result);
                    let mut reader = content.reader()?;
                    drop(content);
                    reader.read_exact(&mut [0])?;
                    begun.send(()).ok().context("the call has ended")?;
                    let _stopped = stops.recv();
                    anyhow::Ok(())
                });
                begins.await?;
                request.executor.note_dep(&parse_addr("//a:holds")?).await?;
                token.cancelled().await;
                drop(stop);
                let read = tokio::task::spawn_blocking(|| reads.join()).await?;
                read.map_err(std::panic::resume_unwind)??;
                request
                    .executor
                    .note_dep(&parse_addr("//a:let_go")?)
                    .await?;
                std::future::pending().await
            }
            "asset" => {
                let read = self.assets()?.asset_cancellable(arg("of")?, token).await;
                Ok(Some(shown(&read?)?))
            }
            // Asks until heph drops the call.
            "asset_let_go" => {
                let read = self.assets()?.asset(arg("of")?).await;
                Ok(Some(shown(&read?)?))
            }
            "plugin_file" => Ok(Some(plugin_sdk::plugin_file("tool")?.to_string())),
            // What heph finds of what the target's args say.
            "queries" => {
                let label = Matcher::Label(arg("label")?.to_owned());
                let below = Matcher::PackagePrefix(arg("not_below")?.into());
                let matcher = Matcher::And(vec![label, Matcher::Not(Box::new(below))]);
                let skip = [arg("skip")?.to_owned()];
                let found = request.executor.query(&matcher, &skip).await?;
                Ok(Some(format!("{found:?}")))
            }
            "states_under" => {
                let found = request.executor.states_under(&arg("of")?.into()).await?;
                Ok(Some(format!("{found:?}")))
            }
            "states_at" => {
                let found = request.executor.states_at(&arg("of")?.into()).await?;
                Ok(Some(format!("{found:?}")))
            }
            // The question of its arg, which nobody answers.
            "gives_up_on" => {
                let (heph, asked) = (&request.executor, parse_addr("//a:asked")?);
                let below = Matcher::PackagePrefix("b".into());
                let asks = async {
                    match arg("of")? {
                        "result" => heph.result(&asked).await.map(drop),
                        "query" => heph.query(&below, &[]).await.map(drop),
                        "states_under" => heph.states_under(&"b".into()).await.map(drop),
                        "states_at" => heph.states_at(&"b".into()).await.map(drop),
                        of => anyhow::bail!("no question {of}"),
                    }
                };
                let gave_up = gives_up(Path::new(arg("dir")?), asks).await?;
                Ok(Some(gave_up.to_owned()))
            }
            // Fails with the text of its arg.
            "quotes" => Err(anyhow::anyhow!(arg("of")?.to_owned()).context("reading the target")),
            // What it hears where heph has no answer.
            "hears" => {
                let (heph, below) = (&request.executor, Matcher::PackagePrefix("b".into()));
                let heard = match arg("of")? {
                    "result" => heph.result(&parse_addr("//a:asked")?).await.map(drop),
                    "query" => heph.query(&below, &[]).await.map(drop),
                    "states_under" => heph.states_under(&"b".into()).await.map(drop),
                    "states_at" => heph.states_at(&"b".into()).await.map(drop),
                    of => anyhow::bail!("no question {of}"),
                };
                let why = heard.err().context("it was answered")?;
                Ok(Some(format!("{why:#}")))
            }
            "asks" => self.uses(request, "//a:asked").await,
            // Uses each other's outputs.
            "one" => self.uses(request, "//a:two").await,
            "two" => self.uses(request, "//a:one").await,
            // Says that it depends on itself.
            "itself" => {
                request.executor.note_dep(addr).await?;
                Ok(Some("no cycle".to_owned()))
            }
            _ => Ok(None),
        }
    }

    async fn uses(&self, request: &GetRequest, other: &str) -> anyhow::Result<Option<String>> {
        request.executor.result(&parse_addr(other)?).await?;
        Ok(Some("no cycle".to_owned()))
    }
}

fn spec(addr: Addr, says: String) -> TargetSpec {
    TargetSpec {
        addr,
        driver: "group".to_owned(),
        config: HashMap::from([("says".to_owned(), Value::String(says))]),
        labels: Vec::new(),
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

impl Provider for Targets {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = self.name.to_owned();
        Ok(ConfigResponse { name })
    }

    fn get<'a>(
        &'a self,
        request: GetRequest,
        token: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            match self.found(&request, token).await {
                Ok(Some(says)) => {
                    let mut spec = spec(request.addr, says);
                    // An engine builds this one.
                    if let ("reads_quietly", Some(runs)) = (&*spec.addr.name, &self.runs) {
                        spec.driver = "makes".to_owned();
                        let runs = Value::String(runs.clone());
                        spec.config.insert("file".to_owned(), runs);
                    }
                    Ok(GetResponse::new(spec))
                }
                Ok(None) => Err(GetError::NotFound),
                Err(why) => Err(GetError::Other(why)),
            }
        })
    }

    fn probe<'a>(
        &'a self,
        _: ProbeRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async { Ok(ProbeResponse { states: Vec::new() }) })
    }

    fn list<'a>(
        &'a self,
        request: ListRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        Box::pin(async move {
            let ListRequest {
                package, executor, ..
            } = request;
            let numbers = numbers(package.as_str())?;
            let targets = numbers.map(move |number| {
                let number = number?;
                let addr = parse_addr(&format!("//{package}:{number}"))?;
                // It is made after `list` has answered: the first page has 1024, and looks one ahead.
                if number == 1025 {
                    futures::executor::block_on(executor.note_dep(&addr))?;
                }
                let mut listed = ListResponse::addr_only(addr);
                if package.as_str().starts_with("no_copy_") {
                    listed.facts = listed.facts.with_driver("d").with_has_copy(false);
                }
                Ok(listed)
            });
            Ok(Box::new(targets) as Box<_>)
        })
    }

    fn list_packages<'a>(
        &'a self,
        request: ListPackagesRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        Box::pin(async move {
            let prefix = request.prefix;
            let packages = numbers(prefix.as_str())?.map(move |number| {
                let pkg = format!("{prefix}/{}", number?).into();
                Ok(ListPackageResponse { pkg })
            });
            Ok(Box::new(packages) as Box<_>)
        })
    }
}

/// What a list has, by the name of the package. `first_<n>` and `no_copy_<n>` have the numbers below
/// `n`. `no_copy_<n>` also reports for each that it writes no copy.
fn numbers(of: &str) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<usize>> + Send>> {
    let Some((how, end)) = of.rsplit_once('_') else {
        anyhow::bail!("no list `{of}`");
    };
    let end: usize = end.parse()?;
    let first = (0..end).map(Ok);
    Ok(match how {
        "first" | "no_copy" => Box::new(first),
        "fails" => {
            let fails = || Err(Diagnostic::new(Stage::Run, "no such number").into());
            let after = (end..end + 9).map(Ok);
            Box::new(first.chain(std::iter::once_with(fails)).chain(after))
        }
        "panics" => Box::new(first.chain(std::iter::once_with(|| panic!("a panic in a list")))),
        // Never ends, and is slow from `end` on.
        "endless" => Box::new((0..).map(move |number| {
            if number >= end {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(number)
        })),
        _ => anyhow::bail!("no list `{of}`"),
    })
}
