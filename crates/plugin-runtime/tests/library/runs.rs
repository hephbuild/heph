//! A plugin's driver runs a target, through heph's own `ManagedDriver` trait. The code of the driver's
//! run is in `fixture/run.rs`.

use super::features::saying;
use super::*;
use hcore::hartifactcontent::{Content, WalkEntry};
use hdriver_support::driver_managed::{
    ManagedDriver, ManagedRunInput, ManagedRunRequest, ManagedRunResponse,
};
use hplugin::driver::outputartifact::{Content as Output, OutputArtifact, Type as OutputType};
use hplugin::driver::targetdef::{Entrypoint, Input, InputMode, InputOrigin, TargetDef, Workdir};
use hplugin::driver::{
    DeferredValue, Foreground, PtyStdio, RunInput, RunOptions, RunRequest, RunStdio, Signal,
    ToolExited, continue_channel, inputartifact, signal_channel, stop_channel,
};
use hproc::proc_exec::{CANCEL_GRACE, DRAIN_DEADLINE};
use hproc::pty::{AsyncPty, open_pty, set_winsize};
use plugin_abi::agree::Switches;
use plugin_abi::protocol::heph_hello;
use std::io::Read;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;
use tokio::io::{AsyncReadExt as _, AsyncWrite};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::oneshot;

/// What heph knows of an artifact that it has staged: the paths, but not the content.
struct Staged(Vec<PathBuf>);

impl Content for Staged {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        anyhow::bail!("the plugin reads the sandbox")
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        anyhow::bail!("the plugin reads the sandbox")
    }

    fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        Ok(self.0.clone())
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok("abc".to_owned())
    }
}

/// A slow sink: it is pending once before each write. It can also fail each write, or block.
#[derive(Default)]
pub(super) struct Sink {
    pub(super) written: Vec<u8>,
    fails: bool,
    waited: bool,
    /// When set, the sink blocks: it takes nothing, and notifies this at each write.
    pub(super) stuck: Option<Arc<tokio::sync::Notify>>,
    /// Ends the block. Without it, a blocked sink stays blocked for ever.
    pub(super) opens: Option<oneshot::Receiver<()>>,
}

impl AsyncWrite for Sink {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Some(asked) = &self.stuck {
            asked.notify_one();
            let Some(opens) = &mut self.opens else {
                return Poll::Pending;
            };
            std::task::ready!(opens.poll_unpin(cx)).expect("the test opens it");
            self.stuck = None;
        }
        self.waited = !self.waited;
        if self.waited {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if self.fails {
            return Poll::Ready(Err(std::io::Error::other("it is full")));
        }
        self.written.extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Runs `//a:t` with `text` in its input file, and returns its one output.
async fn ran(text: &str, stdout: &mut Sink, stderr: &mut Sink) -> anyhow::Result<OutputArtifact> {
    let token = StdCancellationToken::new();
    let done = run("//a:t", None, text, &token, stdout, stderr).await;
    let mut done = done?;
    assert_eq!(done.artifacts.len(), 1);
    Ok(done.artifacts.remove(0))
}

/// The error of the run of `addr`, which must fail.
async fn failure(addr: &str) -> anyhow::Error {
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let token = StdCancellationToken::new();
    let ended = run(addr, None, "x", &token, &mut stdout, &mut stderr).await;
    ended.map(drop).expect_err("a failure")
}

/// Runs `target`, whose name says what the driver does. The target has one input with two files. The first
/// is in the sandbox and contains `text`. The second is below a link that heph made to a directory outside
/// the sandbox. The driver writes what it does to `file`.
async fn run(
    target: &str,
    file: Option<&Path>,
    text: &str,
    token: &StdCancellationToken,
    stdout: &mut Sink,
    stderr: &mut Sink,
) -> anyhow::Result<ManagedRunResponse> {
    let options = RunOptions::default();
    run_with(options, target, file, text, token, stdout, stderr).await
}

/// [`run`] with the caller's `options`. If they are not the default, the target is an entrypoint.
async fn run_with(
    options: RunOptions,
    target: &str,
    file: Option<&Path>,
    text: &str,
    token: &StdCancellationToken,
    stdout: &mut Sink,
    stderr: &mut Sink,
) -> anyhow::Result<ManagedRunResponse> {
    let sinks = (stdout, stderr);
    run_by(&**driver(), options, target, file, text, token, sinks).await
}

fn driver() -> Held<Box<dyn ManagedDriver>> {
    let mut loaded = loaded("drives").expect("a plugin");
    Held(loaded.drivers.pop().expect("one driver").1, loaded.hold)
}

/// [`run_with`] by `driver`. The caller holds the plugin, so it stays when the run is dropped.
pub(super) async fn run_by(
    driver: &dyn ManagedDriver,
    options: RunOptions,
    target: &str,
    file: Option<&Path>,
    text: &str,
    token: &StdCancellationToken,
    (stdout, stderr): (&mut Sink, &mut Sink),
) -> anyhow::Result<ManagedRunResponse> {
    let of = (target, file, text);
    run_on(driver, options, of, token, [stdout, stderr], |_| ()).await
}

/// An ordinary run by `driver`, for a test that only needs to know whether a run works.
pub(super) async fn ran_by(driver: &dyn ManagedDriver) -> anyhow::Result<ManagedRunResponse> {
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let (options, token) = (RunOptions::default(), StdCancellationToken::new());
    let sinks = (&mut stdout, &mut stderr);
    run_by(driver, options, "//a:t", None, "x", &token, sinks).await
}

/// Starts the run `run_id` of `//a:asks_after_it`, which runs in `runner`, and drops it once its `file`
/// says that it has begun.
pub(super) async fn let_go(
    driver: &dyn ManagedDriver,
    run_id: &'static str,
    runner: &str,
    file: &Path,
) {
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let runner = parse_addr(runner).expect("an address");
    let token = StdCancellationToken::new();
    let run = run_on(
        driver,
        RunOptions::default(),
        ("//a:asks_after_it", Some(file), "x"),
        &token,
        [&mut stdout, &mut stderr],
        |request| {
            let mut def = request.request.target.whole().expect("whole").clone();
            def.inputs.push(Input {
                r#ref: runner.into(),
                mode: InputMode::Standard,
                origin_id: "runner".to_owned(),
                annotations: Default::default(),
                hashed: true,
                runtime: false,
                origin: InputOrigin::Runner,
                dep_name: String::new(),
            });
            request.request.target = (&*Box::leak(Box::new(def))).into();
            request.request.run_id = run_id;
        },
    );
    tokio::select! {
        ended = run => panic!("it does not end: {:?}", ended.map(drop)),
        () = until(file, "begun\n") => {}
    }
    assert!(stdout.written.is_empty() && stderr.written.is_empty());
}

/// The text of the one output of a run whose request `edit` has changed.
async fn text_of(
    target: &str,
    edit: impl FnOnce(&mut ManagedRunRequest<'_, '_>),
) -> anyhow::Result<String> {
    text_by(&**driver(), target, edit).await
}

/// [`text_of`] by `driver`.
async fn text_by(
    driver: &dyn ManagedDriver,
    target: &str,
    edit: impl FnOnce(&mut ManagedRunRequest<'_, '_>),
) -> anyhow::Result<String> {
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let token = StdCancellationToken::new();
    let sinks = [&mut stdout, &mut stderr];
    let of = (target, None, "x");
    let done = run_on(driver, Default::default(), of, &token, sinks, edit).await?;
    let [artifact] = &done.artifacts[..] else {
        anyhow::bail!("{} artifacts", done.artifacts.len());
    };
    let Output::Raw(raw) = &artifact.content else {
        anyhow::bail!("not the plugin's content");
    };
    Ok(String::from_utf8(raw.data.clone())?)
}

/// [`run_with`], with a request that `edit` has changed.
async fn run_edited(
    options: RunOptions,
    target: &str,
    file: Option<&Path>,
    text: &str,
    token: &StdCancellationToken,
    sinks: [&mut Sink; 2],
    edit: impl FnOnce(&mut ManagedRunRequest<'_, '_>),
) -> anyhow::Result<ManagedRunResponse> {
    run_on(
        &**driver(),
        options,
        (target, file, text),
        token,
        sinks,
        edit,
    )
    .await
}

/// The driver of `loaded` runs a script that ends at once. The script has the streams of heph's own
/// process.
pub(super) async fn attached_by(mut loaded: Loaded) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("script");
    std::fs::write(&file, "exit 0\n")?;
    let (_signals, relayed) = signal_channel();
    let options = RunOptions::default()
        .with_cwd(dir.path())
        .with_base_env(vec![("PATH".into(), "/bin:/usr/bin".into())])
        .with_stdio(RunStdio::Inherit(Foreground::new(relayed, Vec::new())));
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let token = StdCancellationToken::new();
    let sinks = (&mut stdout, &mut stderr);
    let (_, driver) = loaded.drivers.pop().expect("one driver");
    let target = "//a:script_attached";
    let ran = run_by(&*driver, options, target, Some(&file), "x", &token, sinks);
    let ran = tokio::time::timeout(LONG, ran).await;
    match ran.expect("it ends") {
        // The fixture returns every exit of its program as an error, also exit code 0.
        Err(why) if process_exit(&why) == Some(Exit::Code(0)) => Ok(()),
        ran => ran.map(drop),
    }
}

/// [`run_edited`] by `driver`.
async fn run_on(
    driver: &dyn ManagedDriver,
    options: RunOptions,
    (target, file, text): (&str, Option<&Path>, &str),
    token: &StdCancellationToken,
    [stdout, stderr]: [&mut Sink; 2],
    edit: impl FnOnce(&mut ManagedRunRequest<'_, '_>),
) -> anyhow::Result<ManagedRunResponse> {
    let entrypoint = Entrypoint::new(false, Workdir::Caller).with_pty();
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let sandbox = dir.path().join("sandbox");
    let (ws, stage) = (sandbox.join("ws"), dir.path().join("stage"));
    std::fs::create_dir_all(ws.join("a")).expect("a sandbox");
    std::fs::create_dir_all(&stage).expect("a stage");
    std::fs::write(ws.join("a/plain"), text).expect("a file");
    std::fs::write(stage.join("deep"), "+").expect("a staged file");
    let program = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(stage.join("deep"), program).expect("its mode");
    symlink(&stage, ws.join("a/linked")).expect("a link");

    let addr = |addr: &str| parse_addr(addr).expect("an address");
    let def = TargetDef {
        addr: addr(target),
        raw_def: Arc::new(serde_json::json!({"file": file})),
        inputs: vec![Input {
            r#ref: addr("//a:dep").into(),
            mode: InputMode::Standard,
            origin_id: "dep".to_owned(),
            annotations: Default::default(),
            hashed: true,
            runtime: true,
            origin: InputOrigin::Unspecified,
            dep_name: String::new(),
        }],
        entrypoint: (!options.is_default()).then_some(entrypoint),
        ..Default::default()
    };
    let paths = ["a/plain", "a/linked/deep"].map(PathBuf::from).to_vec();
    let input = RunInput {
        artifact: inputartifact::InputArtifact {
            r#type: inputartifact::Type::Dep,
            origin_id: "dep".to_owned(),
            content: Arc::new(Staged(paths)),
        },
        hash: Default::default(),
        origin_id: "dep".to_owned(),
        source_addr: addr("//a:dep"),
        filters: Vec::new(),
        annotations: Default::default(),
    };
    let id = "a request".to_owned();
    let mut stdin = &b"in:"[..];
    let mut request = RunRequest::new(&id, &def, sandbox.clone());
    request.tree_root_path = dir.path().to_owned();
    request.hashin = Some("k1");
    request.stdin = Some(&mut stdin);
    request.stdout = Some(stdout);
    request.stderr = Some(stderr);
    request.options = options;
    let mut request = ManagedRunRequest {
        request,
        sandbox_dir: sandbox,
        sandbox_pkg_dir: ws.join("a"),
        inputs: vec![ManagedRunInput {
            input,
            list_path: None,
            unpack_root: ws.clone(),
            stage: None,
        }],
        sandbox_ws_dir: ws,
    };
    edit(&mut request);
    driver.run(request, token).await
}

/// A driver gets an option with the references that heph resolved. The plugin never searches a resolved
/// value for references again. heph refuses a resolved option that does not say which parts of it are
/// values, and the error does not show the option.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_gets_its_options_with_every_reference_resolved() {
    let text = "k=${read://a:b} $$ ${HOME:-x} -j${resource:cpu}";
    let resolved = hcore::template::substitute(text, hcore::template::DEFERRED_KINDS, |r| {
        Ok(match r.arg {
            "cpu" => "3".to_owned(),
            _ => "${read://a:b}".to_owned(),
        })
    });
    let resolved = resolved.expect("substituted");
    let got = text_of("//a:resolves", |r| {
        let value = DeferredValue::Ready(resolved);
        r.request.deferred.insert(text.to_owned(), value);
    });
    let got = got.await.expect("a run");
    assert_eq!(got, "k=${read://a:b} $$ ${HOME:-x} -j3");

    let why = text_of("//a:resolves", |r| {
        let value = DeferredValue::ready("k=MARKER");
        r.request.deferred.insert(text.to_owned(), value);
    });
    let why = format!("{:#}", why.await.expect_err("refused"));
    assert!(why.contains(text) && !why.contains("MARKER"), "{why}");
}

/// The driver starts a program that reads the CAs of the run from the file that heph names. Without the
/// feature the run goes on, and the program gets no file. heph knows in each case whether the file
/// reaches the driver.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_of_a_run_reads_the_cas_that_heph_gives() {
    let dir = tempfile::tempdir().expect("a directory");
    let bundle = dir.path().join("cas.pem");
    std::fs::write(&bundle, "the CAs").expect("the bundle");
    let newest = heph_hello("heph").expect("its hello").max;
    for (heph, plugin, gets) in [
        (newest, "", true),
        // An older plugin, an older heph, and both.
        (newest, "max=2", false),
        (2, "", false),
        (2, "max=2", false),
        // Both speak the newest number, and the plugin does not have the feature.
        (newest, "-run.ca_bundle", false),
    ] {
        let at = format!("heph of {heph}, plugin: {plugin:?}");
        let home = tempfile::tempdir().expect("a home");
        let mut given = given("drives", home.path());
        let own = heph_hello("heph").expect("its hello");
        let max = heph.to_string();
        let switches = Switches::parse(Some(max.as_ref()), None, &own);
        given.switches = switches.expect("switches");
        let load = || load(&library(), &given, Handle::current());
        let mut loaded = saying(plugin, load).expect(&at).expect(&at);
        let (_, driver) = loaded.drivers.pop().expect("one driver");
        assert_eq!(driver.gets_ca_bundle(), gets, "{at}");

        for (given, wanted) in [
            (Some(&bundle), if gets { "the CAs" } else { "no bundle" }),
            (None, "no bundle"),
        ] {
            let edit = |r: &mut ManagedRunRequest<'_, '_>| r.request.ca_bundle = given.cloned();
            let got = text_by(&*driver, "//a:trusts", edit).await;
            assert_eq!(got.expect(&at), wanted, "{at}, {given:?}");
        }
    }
}

/// Inputs can share an id. Each of them then lists the files of all of them, as in heph's own drivers.
/// Otherwise a driver that looks only at the first input would silently lose the other members of a group.
#[tokio::test(flavor = "multi_thread")]
async fn an_input_lists_the_files_of_all_that_share_its_id() {
    let got = text_of("//a:lists", |request| {
        let ws = request.sandbox_ws_dir.clone();
        let mut add = |r#type, id: &str, from: &str, file: &str| {
            std::fs::write(ws.join(file), format!("of {from}")).expect("a file");
            let input = RunInput {
                artifact: inputartifact::InputArtifact {
                    r#type,
                    origin_id: id.to_owned(),
                    content: Arc::new(Staged(vec![PathBuf::from(file)])),
                },
                hash: Default::default(),
                origin_id: id.to_owned(),
                source_addr: parse_addr(from).expect("an address"),
                filters: Vec::new(),
                annotations: Default::default(),
            };
            request.inputs.push(ManagedRunInput {
                input,
                list_path: None,
                unpack_root: ws.clone(),
                stage: None,
            });
        };
        add(inputartifact::Type::Dep, "dep", "//a:second", "a/second");
        add(inputartifact::Type::Support, "dep", "//a:lib", "a/lib");
        add(inputartifact::Type::Dep, "other", "//a:other", "a/other");
    });
    let got = got.await.expect("a run");
    let expected = "\
        //a:dep: a/linked/deep a/plain a/second\n\
        //a:second: a/linked/deep a/plain a/second\n\
        refused: no list file for the input from //a:lib (support inputs have no list file)\n\
        //a:other: a/other";
    let (lists, single) = got.split_once("\ndep: ").expect("what it says of one file");
    assert_eq!(lists, expected);
    assert!(
        single.starts_with("//a:dep must produce exactly one file, but it produced 3 ("),
        "{single}"
    );
    assert!(single.ends_with("other is of //a:other\n"), "{single}");
}

/// Writes `file` below `root`, and returns an input from `from` that has only this file.
fn one_file(from: &str, root: &Path, file: &str, annotations: &[&str]) -> ManagedRunInput {
    let at = root.join(file);
    std::fs::create_dir_all(at.parent().expect("a directory")).expect("a sandbox");
    std::fs::write(at, format!("of {from}")).expect("a file");
    let input = RunInput {
        artifact: inputartifact::InputArtifact {
            r#type: inputartifact::Type::Dep,
            origin_id: "dep".to_owned(),
            content: Arc::new(Staged(vec![PathBuf::from(file)])),
        },
        hash: Default::default(),
        origin_id: "dep".to_owned(),
        source_addr: parse_addr(from).expect("an address"),
        filters: Vec::new(),
        annotations: annotations
            .iter()
            .map(|a| ((*a).to_owned(), "true".to_owned()))
            .collect(),
    };
    ManagedRunInput {
        input,
        list_path: None,
        unpack_root: root.to_owned(),
        stage: None,
    }
}

/// A driver can read which target a file came from, but only for the inputs that asked for it. If two
/// targets have the same file, the answer is the address that sorts first, whatever the order of the
/// inputs. The cache key does not hold that order, so the answer must not depend on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_gets_the_producer_of_each_file_of_an_input_that_asked() {
    const ASKS: &[&str] = &["source_map"];
    for turned in [false, true] {
        let got = text_of("//a:maps", |request| {
            let ws = request.sandbox_ws_dir.clone();
            let beside = request.sandbox_dir.join("exec_beside");
            let mut support = one_file("//a:lib", &ws, "a/lib", ASKS);
            support.input.artifact.r#type = inputartifact::Type::Support;
            let mut filtered = one_file("//a:filtered", &ws, "a/filtered", ASKS);
            filtered.input.filters = vec!["b/**".to_owned()];
            let mut all = vec![
                one_file("//a:z", &ws, "a/both", ASKS),
                one_file("//a:b@k=v", &ws, "a/both", ASKS),
                one_file("//a:z", &ws, "a/of z", ASKS),
                one_file("//a:silent", &ws, "a/silent", &[]),
                one_file("//a:beside", &beside, "a/beside", ASKS),
                support,
                filtered,
            ];
            if turned {
                all.reverse();
            }
            request.inputs.extend(all);
        });
        assert_eq!(
            got.await.expect("a run"),
            "a/both: //a:b@k=v\na/of z: //a:z\n",
            "{turned}"
        );
    }
}

/// An empty source map, for an input that asked, is not the same as no source map, when no input asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_has_a_source_map_only_where_an_input_asked() {
    let silent = text_of("//a:maps", |_| ());
    assert_eq!(silent.await.expect("a run"), "no source map");
    let nothing = text_of("//a:maps", |request| {
        let beside = request.sandbox_dir.join("exec_beside");
        let input = one_file("//a:beside", &beside, "a/beside", &["source_map"]);
        request.inputs.push(input);
    });
    assert_eq!(nothing.await.expect("a run"), "");
}

/// The exit that a run reports is the target's exit, even when the type of its error has no exit. The exit
/// of another program, which the error only mentions, is not the target's.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_exit_that_a_run_says_is_the_targets() {
    for (addr, exit, says) in [
        (
            "//a:exits",
            Some(Exit::Code(3)),
            "process exited with status 3",
        ),
        (
            "//a:is_killed",
            Some(Exit::Signal(9)),
            "process was killed by signal 9 (SIGKILL)",
        ),
        ("//a:finds", Some(Exit::Code(4)), "found 2 issues"),
        ("//a:fails", None, "reading the options: no such option"),
        ("//a:gives_up", None, "giving up: cancelled"),
        (
            "//a:asks_another",
            None,
            "asking git: process exited with status 3",
        ),
    ] {
        let why = failure(addr).await;
        assert_eq!(process_exit(&why), exit, "{addr}: {why:#}");
        let words = hcore::hmemoizer::chain_message(&why);
        // The exit of a process is not a failure of the plugin, so its text does not name the plugin.
        let words = match why.is::<ProcessFailed>() {
            true => words,
            false => without_guest("drives", &words),
        };
        assert!(words.starts_with(says), "{addr}: {words}");
        assert!(!is_cancelled(&why), "{addr}");
    }
    // An error with an exit keeps its whole diagnostic, and not only its text.
    let found = failure("//a:finds").await;
    let found = find_diagnostic(&found).expect("a diagnostic");
    assert_eq!(
        (&*found.message, found.stage),
        ("found 2 issues", Stage::Run)
    );
    let another = failure("//a:asks_another").await;
    let another = another.downcast_ref::<ProcessFailed>();
    assert_eq!(another.expect("its type").exit, Some(Exit::Code(3)));
}

/// Waits until the fixture has written `text` to `file`.
pub(super) async fn until(file: &Path, text: &str) {
    let written = async {
        while std::fs::read_to_string(file).expect("a file") != text {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(LONG, written).await.expect("in time");
}

/// The error of a failed run holds the artifacts that the run left, with their bytes.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_run_leaves_its_log_and_files() {
    let why = failure("//a:keeps").await;
    assert_eq!(process_exit(&why), Some(Exit::Code(1)));
    let left = hplugin::error::failure_artifacts(&why).expect("what it left");
    let left = left.0.iter().map(|artifact| {
        let Output::Raw(raw) = &artifact.content else {
            panic!("not the plugin's content");
        };
        let log = matches!(artifact.r#type, OutputType::Log);
        (&*artifact.name, log, String::from_utf8_lossy(&raw.data))
    });
    let left: Vec<_> = left.collect();
    let expected = [
        ("log.txt", true, "of log.txt".into()),
        ("report.xml", false, "of report.xml".into()),
    ];
    assert_eq!(left, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panic_in_a_run_is_its_failure() {
    let why = failure("//a:panics").await;
    assert!(
        format!("{why:#}").contains("a panic in a driver"),
        "{why:#}"
    );
    assert_eq!(process_exit(&why), None);
    assert!(!is_cancelled(&why));
}

/// A run that heph stops ends as a cancel, and never as a failure of the target. A run that heph drops
/// ends in the plugin too.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_heph_stops_leaves_nothing() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = |name: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, "").expect("a file");
        file
    };
    let token = StdCancellationToken::new();

    let stops = file("stops");
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let ends = run(
        "//a:stops",
        Some(&stops),
        "x",
        &token,
        &mut stdout,
        &mut stderr,
    );
    let cancel = async {
        until(&stops, "begun").await;
        token.cancel();
    };
    let (ended, ()) = futures::join!(ends, cancel);
    let why = ended.map(drop).expect_err("a cancel");
    assert!(is_cancelled(&why), "{why:#}");
    assert_eq!(process_exit(&why), None);
    assert!(hplugin::error::failure_artifacts(&why).is_none());

    // The token is still cancelled, so the next run does not start.
    let not_begun = file("not_begun");
    let ended = run(
        "//a:stops",
        Some(&not_begun),
        "x",
        &token,
        &mut stdout,
        &mut stderr,
    )
    .await;
    let why = ended.map(drop).expect_err("a cancel");
    assert!(is_cancelled(&why), "{why:#}");
    assert_eq!(std::fs::read_to_string(&not_begun).expect("a file"), "");

    let ticks = file("ticks");
    let token = StdCancellationToken::new();
    let mut never = Box::pin(run(
        "//a:ticks",
        Some(&ticks),
        "x",
        &token,
        &mut stdout,
        &mut stderr,
    ));
    tokio::select! {
        _ = &mut never => panic!("it does not end"),
        () = until(&ticks, "begun") => {}
    }
    drop(never);
    until(&ticks, "begun dropped").await;
}

/// A cancel that comes before the plugin has the run is not lost. If it were, the run would never end.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_is_cancelled_early_ends() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("says");
    std::fs::write(&file, "").expect("a file");
    let driver = driver();
    for round in ROUNDS {
        let ended = cancelled_in(round, async |token| {
            let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
            let (options, sinks) = (RunOptions::default(), (&mut stdout, &mut stderr));
            let file = Some(&*file);
            run_by(&**driver, options, "//a:stops", file, "x", token, sinks).await
        });
        let why = ended.await.map(drop).expect_err("a cancel");
        assert!(is_cancelled(&why), "round {round}: {why:#}");
        assert_eq!(process_exit(&why), None, "round {round}");
    }
}

/// Two runs of one driver are active, and heph cancels one of them. The other goes on, and still hears of
/// its own cancel.
#[tokio::test(flavor = "multi_thread")]
async fn two_runs_are_cancelled_each_by_itself() {
    let dir = tempfile::tempdir().expect("a directory");
    let driver = driver();
    let runs = ["first", "second"].map(|name| {
        let file = dir.path().join(name);
        std::fs::write(&file, "").expect("a file");
        let (token, driver) = (StdCancellationToken::new(), &driver);
        let of = (file.clone(), token.clone());
        let ends = Box::pin(async move {
            let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
            let (options, sinks) = (RunOptions::default(), (&mut stdout, &mut stderr));
            let file = Some(&*of.0);
            let ended = run_by(&***driver, options, "//a:stops", file, "x", &of.1, sinks);
            ended.await.map(drop).expect_err("a cancel")
        });
        (file, token, ends)
    });
    let [
        (first_file, first_token, mut first),
        (second_file, second_token, mut second),
    ] = runs;
    let begun = async { futures::join!(until(&first_file, "begun"), until(&second_file, "begun")) };
    tokio::select! {
        _ = futures::future::join(&mut first, &mut second) => panic!("nobody stops them"),
        _ = begun => {}
    }
    second_token.cancel();
    let why = tokio::select! {
        why = &mut second => why,
        why = &mut first => panic!("nobody stops the first: {why:#}"),
    };
    assert!(is_cancelled(&why), "{why:#}");
    // After this full run, a cancel that wrongly reached the first run would have ended it.
    ran_by(&**driver).await.expect("a run");
    assert!((&mut first).now_or_never().is_none());
    first_token.cancel();
    let why = tokio::time::timeout(LONG, first).await.expect("in time");
    assert!(is_cancelled(&why), "{why:#}");
}

/// This is what happens at a Ctrl-C while several targets of one plugin run.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_of_a_request_ends_each_of_its_runs() {
    let dir = tempfile::tempdir().expect("a directory");
    let (driver, token) = (driver(), StdCancellationToken::new());
    let files = ["first", "second"].map(|name| dir.path().join(name));
    let ends = files.each_ref().map(|file| {
        std::fs::write(file, "").expect("a file");
        let (driver, token) = (&driver, &token);
        async move {
            let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
            let (options, sinks) = (RunOptions::default(), (&mut stdout, &mut stderr));
            let ended = run_by(
                &***driver,
                options,
                "//a:stops",
                Some(file),
                "x",
                token,
                sinks,
            );
            ended.await.map(drop).expect_err("a cancel")
        }
    });
    let cancels = async {
        for file in &files {
            until(file, "begun").await;
        }
        token.cancel();
    };
    let all = futures::future::join(futures::future::join_all(ends), cancels);
    let (ended, ()) = tokio::time::timeout(LONG, all).await.expect("in time");
    assert_eq!(ended.len(), 2);
    for why in ended {
        assert!(is_cancelled(&why), "{why:#}");
        // Each run writes this from what its token in the plugin says.
        assert!(format!("{why:#}").contains("timed out: false"), "{why:#}");
    }
}

/// heph drops the run of `addr` while the run writes its output, and the driver ends.
async fn ends_while_its_output_is_written(addr: &str) {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("says");
    std::fs::write(&file, "").expect("a file");
    let asked = Arc::new(tokio::sync::Notify::new());
    let mut stdout = Sink {
        stuck: Some(asked.clone()),
        ..Default::default()
    };
    let (mut stderr, token) = (Sink::default(), StdCancellationToken::new());
    // Keep the plugin: the end of its connection would end every call, and hide a run that stays.
    let driver = driver();
    let mut never = Box::pin(run_by(
        &**driver,
        RunOptions::default(),
        addr,
        Some(&file),
        "x",
        &token,
        (&mut stdout, &mut stderr),
    ));
    tokio::select! {
        _ = &mut never => panic!("it does not end"),
        () = asked.notified() => {}
    }
    drop(never);
    until(&file, "ended").await;
}

/// The driver ignores that heph refuses its output, and never ends by itself. Its future is dropped.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_ends_whose_output_heph_never_takes() {
    ends_while_its_output_is_written("//a:waits_for_its_output").await;
}

/// The driver blocks a thread until heph takes its output, so a drop cannot end it. heph refuses the
/// output, and the thread goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_goes_on_whose_output_heph_never_takes() {
    ends_while_its_output_is_written("//a:blocks_for_its_output").await;
}

/// heph stops a run while its sink takes nothing, as after a Ctrl-S. The plugin hears of the stop and of
/// its reason at once. Before the stop the plugin can write only as much as heph has room for. Once the
/// sink takes output again, everything that the plugin wrote arrives in order.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_does_not_wait_for_the_output() {
    let dir = tempfile::tempdir().expect("a directory");
    let driver = driver();
    for timed_out in [false, true] {
        let file = dir.path().join(format!("says {timed_out}"));
        std::fs::write(&file, "").expect("a file");
        let asked = Arc::new(tokio::sync::Notify::new());
        let (open, opens) = oneshot::channel();
        let mut stdout = Sink {
            stuck: Some(asked.clone()),
            opens: Some(opens),
            ..Default::default()
        };
        let (mut stderr, token) = (Sink::default(), StdCancellationToken::new());
        let sinks = (&mut stdout, &mut stderr);
        let (options, target) = (RunOptions::default(), "//a:prints_until_stopped");
        let run = run_by(&**driver, options, target, Some(&file), "x", &token, sinks);
        let stops = async {
            asked.notified().await;
            match timed_out {
                true => token.cancel_timed_out(),
                false => token.cancel(),
            }
            // The one line that heph has not taken yet.
            until(&file, &format!("1 lines, timed out: {timed_out}")).await;
            open.send(()).expect("the run waits for it");
        };
        let ended = tokio::time::timeout(LONG * 2, futures::future::join(run, stops)).await;
        let why = ended.expect("in time").0.map(drop).expect_err("a stop");
        assert!(is_cancelled(&why), "{why:#}");
        let written = String::from_utf8_lossy(&stdout.written);
        assert_eq!(written, "line 0\nthe last words");
    }
}

/// This variable is set in the test process whose own streams a run gets.
const STREAMS: &str = "PLUGIN_RUNTIME_TEST_STREAMS";

/// A run in its caller's place starts a process that reads and writes the streams of heph's own process.
/// The process gets the signals that heph passes on, also one that came before the run started. heph hears
/// of the end of the process only once the process is gone, but does not wait for the driver to finish.
/// [`a_run_has_its_callers_own_streams`] starts this test in a separate process.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_in_its_callers_place() {
    if std::env::var_os(STREAMS).is_none() {
        return;
    }
    for early in [false, true] {
        let ends = in_its_callers_place(early);
        let ends = tokio::time::timeout(LONG, ends).await;
        assert!(ends.is_ok(), "early {early}: it never ends");
    }
}

async fn in_its_callers_place(early: bool) {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("begins");
    std::fs::write(&file, "").expect("a file");
    let (signals, relayed) = signal_channel();
    let signal = || {
        signals
            .send(Signal::from_raw(libc::SIGTERM))
            .expect("a run");
    };
    if early {
        signal();
    }
    let (exited, told) = channel();
    let (said, heard) = (dir.path().join("begins.pid"), file.with_extension("heard"));
    let hook = ToolExited::new(move || {
        // An early signal can end the program before it writes its process id.
        let pid = std::fs::read_to_string(&said).unwrap_or_default();
        let pid = pid.parse::<libc::pid_t>().ok();
        // SAFETY: signal 0 only asks whether the process is there. A process that nobody has waited for
        // still counts as there.
        let is_there = |pid| unsafe { libc::kill(pid, 0) } == 0;
        exited.send(pid.map(is_there)).expect("a listener");
        std::fs::write(&heard, "").expect("a file");
    });
    let foreground = Foreground::new(relayed, Vec::new()).with_on_exit(hook);
    let options = RunOptions::default()
        .with_cwd(dir.path())
        .with_base_env(vec![("PATH".into(), "/bin:/usr/bin".into())])
        .with_stdio(RunStdio::Inherit(foreground));

    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let token = StdCancellationToken::new();
    let ends = run_with(
        options,
        "//a:attached",
        Some(&file),
        "x",
        &token,
        &mut stdout,
        &mut stderr,
    );
    let tells = async {
        if !early {
            until(&file, "begun").await;
            signal();
        }
    };
    let (ended, ()) = futures::join!(ends, tells);
    let why = ended.map(drop).expect_err("an exit");
    let exit = process_exit(&why);
    // An early signal can come before the program has set its trap. The signal then kills the program.
    let died = early && exit == Some(Exit::Signal(libc::SIGTERM));
    assert!(died || exit == Some(Exit::Code(3)), "{why:#}");
    let gone = told.try_recv().expect("heph hears of its end");
    assert!(gone == Some(false) || early && gone.is_none(), "{gone:?}");
    signals.closed().await;
    assert!(stdout.written.is_empty() && stderr.written.is_empty());
}

#[test]
fn a_run_has_its_callers_own_streams() {
    let exe = std::env::current_exe().expect("this test's path");
    let mut ran = Command::new(exe)
        .args(["--exact", "runs::a_run_in_its_callers_place", "--nocapture"])
        .env(STREAMS, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running one test");
    let mut stdin = ran.stdin.take().expect("stdin");
    stdin.write_all(b"typed\n").expect("a line");
    let ran = ran.wait_with_output().expect("its end");
    let out = String::from_utf8_lossy(&ran.stdout);
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{out}{said}");
    assert!(out.contains("1 passed"), "{out}");
    assert!(out.contains("out: typed\ntold\n"), "{out}");
    assert!(said.contains("err: typed\n"), "{said}");
}

async fn line(terminal: &mut AsyncPty) -> String {
    let mut line = Vec::new();
    while line.last() != Some(&b'\n') {
        line.push(terminal.read_u8().await.expect("a byte"));
    }
    String::from_utf8_lossy(&line).trim_end().to_owned()
}

async fn in_time<T>(end: &str, what: &str, comes: impl Future<Output = T>) -> T {
    let came = tokio::time::timeout(LONG, comes).await;
    assert!(came.is_ok(), "{end}: {what} does not come");
    came.expect("in time")
}

/// A program on a terminal that heph made sees the size of the terminal and each change of it. It stops and
/// continues with heph. However its run ends, the program is then gone, and heph reads the end of the
/// terminal.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_on_a_terminal_lets_go_of_it() {
    let dir = tempfile::tempdir().expect("a directory");
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    for end in ["exits", "is cancelled", "panics", "is dropped"] {
        let (master, slave) = open_pty().expect("a terminal");
        set_winsize(&master, (24, 80)).expect("a size");
        let mut terminal = AsyncPty::new(master).expect("heph's side of it");
        let (signals, relayed) = signal_channel();
        let (stopped, mut stops) = stop_channel();
        let (continues, resumed) = continue_channel();
        let (exited, told) = channel();
        let hook = ToolExited::new(move || exited.send(()).expect("a listener"));
        let foreground = Foreground::new(relayed, Vec::new()).with_on_exit(hook);
        let pty = PtyStdio::new(foreground, slave, stopped, resumed);
        let options = RunOptions::default()
            .with_cwd(dir.path())
            .with_base_env(vec![("PATH".into(), "/bin:/usr/bin".into())])
            .with_stdio(RunStdio::Pty(pty));
        let target = match end {
            "panics" => "//a:panics_attached",
            _ => "//a:attached",
        };
        let token = StdCancellationToken::new();
        let mut run = Box::pin(run_with(
            options,
            target,
            Some(dir.path()),
            "x",
            &token,
            &mut stdout,
            &mut stderr,
        ));
        let send = |signal| signals.send(Signal::from_raw(signal)).expect("a run");
        let talks = async {
            let first = in_time(end, "its first line", line(&mut terminal)).await;
            let (pid, size) = first.split_once(' ').expect("two words");
            assert_eq!(size, "24 80");
            set_winsize(&terminal, (50, 132)).expect("a size");
            let changed = in_time(end, "its new size", line(&mut terminal)).await;
            assert_eq!(changed, "50 132");
            if end == "exits" {
                send(libc::SIGSTOP);
                let stop = in_time(end, "its stop", stops.recv()).await;
                stop.expect("a stop");
                continues.send(()).expect("a run");
            }
            pid.parse::<libc::pid_t>().expect("a process")
        };
        let pid = tokio::select! {
            ended = &mut run => panic!("{end}: over already: {:?}", ended.map(drop)),
            pid = talks => pid,
        };
        match end {
            "exits" | "panics" => send(libc::SIGTERM),
            "is cancelled" => token.cancel(),
            _ => {}
        }
        // Read the terminal while the run ends, as heph does. macOS keeps the process that leads the session
        // of a terminal until everything written to the terminal is read.
        let mut rest = Vec::new();
        let run = async {
            match end {
                "is dropped" => {
                    drop(run);
                    None
                }
                _ => Some(run.await),
            }
        };
        let ends = async { tokio::join!(run, terminal.read_to_end(&mut rest)) };
        let ends = tokio::time::timeout(LONG, ends).await;
        let (ended, read) = ends.unwrap_or_else(|_| panic!("{end}: something of it is left"));
        read.expect("its end");
        let rest = String::from_utf8_lossy(&rest);
        assert_eq!(rest.contains("told"), end == "exits", "{end}: {rest}");
        if let Some(ended) = ended {
            let why = ended.map(drop).expect_err("a failure");
            let exit = match end {
                "exits" => Some(Exit::Code(3)),
                "is cancelled" => Some(Exit::Signal(9)),
                _ => None,
            };
            assert_eq!(process_exit(&why), exit, "{end}: {why:#}");
            let panicked = format!("{why:#}").contains("a panic beside a program");
            assert_eq!(panicked, end == "panics", "{end}: {why:#}");
        }
        assert_eq!(told.try_recv().is_ok(), end == "exits", "{end}");
        let closed = async {
            signals.closed().await;
            // SAFETY: signal 0 only asks whether the process is there.
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let closed = tokio::time::timeout(LONG, closed).await;
        closed.unwrap_or_else(|_| panic!("{end}: something of it is left"));
    }
    assert!(stdout.written.is_empty() && stderr.written.is_empty());
}

/// Where the program of a run is. heph reads the output of a captured program. The other two are in their
/// caller's place.
#[derive(Clone, Copy, Debug)]
enum Place {
    Captured,
    Inherits,
    OnTerminal,
}

#[derive(Clone, Copy, Debug)]
enum End {
    Exits,
    Cancelled,
    Dropped,
    /// When one run fails, heph does this to the other runs: nothing polls them after the cancel.
    CancelledAndDropped,
}

/// What a program does at a SIGINT.
const LISTENS: &str = "echo told >&9; exit 4";
const IGNORES: &str = "";

/// How a script with a trap for SIGINT waits: in a busy loop, because a bash that waits for a command is
/// not reliable. If the signal comes just as that command ends by itself, bash forgets the signal and never
/// runs the trap. With `sleep 0.01` this happens about once in 2,000 times. With `sleep 0.01 & wait $!`
/// the bash of macOS crashes about once in 80,000 times.
pub(super) const LISTENING: &str = ":";

/// How the program of a run ended.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Went {
    ByItself,
    /// Its trap for SIGINT ended it.
    Told,
    Killed,
    /// Killed after the time that a program has to end after a SIGINT.
    KilledLate,
}

/// Polls a pipe instead of blocking in `read`. When the last writer of a named pipe goes, macOS sometimes
/// does not wake a thread that waits in `read`: about once in 40,000 times on a busy machine.
struct Asks(std::fs::File);

impl Read for Asks {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.0.read(into) {
                Err(why) if why.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                read => return read,
            }
        }
    }
}

/// Makes the named pipe `at`, and returns the lines written to it. The lines end once every process that
/// had the pipe open is gone.
pub(super) fn lines_of(at: PathBuf) -> UnboundedReceiver<String> {
    let made = Command::new("mkfifo").arg(&at).status();
    assert!(made.expect("running mkfifo").success());
    let (says, said) = unbounded_channel();
    std::thread::spawn(move || {
        let pipe = std::fs::File::open(at).expect("the pipe");
        // SAFETY: the file is open. The open returned, so a writer had the pipe open. An end of file that is
        // read from here on is therefore a real one.
        let set = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
        for line in BufReader::new(Asks(pipe)).lines() {
            // The test may have stopped listening.
            let _unheard = says.send(line.expect("a line"));
        }
    });
    said
}

/// What happens to the background job that the program of a run has started.
#[derive(Clone, Copy, Debug)]
enum Job {
    Stays,
    Killed,
}

/// Runs a program that does `trap` at a SIGINT and has started a background job. The job ignores SIGINT and
/// SIGHUP, and ends when the test tells it to. The program says that it has begun only once the job ignores
/// these signals. Returns the exit of the run and how the program ended, after a check that the job ended as
/// `job_is` says. Both processes end by themselves when the test's directory is deleted.
async fn left(place: Place, trap: &str, end: End, job_is: Job) -> (Option<Exit>, Went) {
    let next = async |lines: &mut UnboundedReceiver<String>| {
        let line = tokio::time::timeout(LONG, lines.recv()).await;
        assert!(
            line.is_ok(),
            "{place:?}, {trap:?}, {end:?}: something of it is left"
        );
        line.expect("in time")
    };
    let dir = tempfile::tempdir().expect("a directory");
    let mut program = lines_of(dir.path().join("program"));
    let mut job = lines_of(dir.path().join("job"));
    let passes = if trap == IGNORES {
        "sleep 0.01"
    } else {
        LISTENING
    };
    let script = format!(
        "cd \"${{0%/*}}\"; exec 8>job 9>program\n\
         (trap '' INT HUP; : >ignores; until [ -e go ]; do [ -e job ] || exit; sleep 0.01; done; \
         echo there >&8) 9>&- </dev/null >/dev/null 2>&1 &\n\
         until [ -e ignores ]; do [ -e job ] || exit; sleep 0.01; done\n\
         exec 8>&-; trap '{trap}' INT; echo begun >&9\n\
         until [ -e end ]; do [ -e job ] || exit; {passes}; done; echo by itself >&9; exit 3\n"
    );
    let write = |name: &str, text: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, text).expect("a file");
        file
    };
    let file = write("script", &script);

    let (signals, relayed) = signal_channel();
    let foreground = Foreground::new(relayed, Vec::new());
    let mut terminal = None;
    let stdio = match place {
        Place::Captured => RunStdio::Captured,
        Place::Inherits => RunStdio::Inherit(foreground),
        Place::OnTerminal => {
            let (master, slave) = open_pty().expect("a terminal");
            let (stopped, stops) = stop_channel();
            let (continues, resumed) = continue_channel();
            terminal = Some((master, stops, continues));
            RunStdio::Pty(PtyStdio::new(foreground, slave, stopped, resumed))
        }
    };
    let (options, target) = match stdio {
        RunStdio::Captured => (RunOptions::default(), "//a:script"),
        stdio => {
            let options = RunOptions::default()
                .with_cwd(dir.path())
                .with_base_env(vec![("PATH".into(), "/bin:/usr/bin".into())])
                .with_stdio(stdio);
            (options, "//a:script_attached")
        }
    };
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let token = StdCancellationToken::new();
    let sinks = (&mut stdout, &mut stderr);
    let driver = driver();
    let run = run_by(&**driver, options, target, Some(&file), "x", &token, sinks);
    let mut run = Box::pin(run);
    let begun = tokio::select! {
        begun = next(&mut program) => begun,
        ended = &mut run => panic!("over already: {:?}", ended.map(drop)),
    };
    assert_eq!(begun.as_deref(), Some("begun"));

    let asked = Instant::now();
    let mut exit = None;
    if matches!(end, End::Dropped | End::CancelledAndDropped) {
        if matches!(end, End::CancelledAndDropped) {
            token.cancel();
        }
        drop(run);
    } else {
        if matches!(end, End::Cancelled) {
            token.cancel();
        } else {
            write("end", "");
        }
        let ended = tokio::time::timeout(LONG, run).await.expect("in time");
        exit = process_exit(&ended.map(drop).expect_err("a failure"));
    }
    let given_up = asked.elapsed() >= DRAIN_DEADLINE;
    let last = next(&mut program).await;
    if last.is_some() {
        assert_eq!(next(&mut program).await, None);
    }
    let late = asked.elapsed() >= CANCEL_GRACE;
    let went = match last.as_deref() {
        Some("by itself") => Went::ByItself,
        Some(last) => {
            assert_eq!(last, "told", "{place:?}, {end:?}");
            Went::Told
        }
        None if late => Went::KilledLate,
        None => Went::Killed,
    };
    // Do not tell a job to go that heph must kill. heph kills it only after the program is gone, and
    // nothing waits for a dropped run, so the job may still be there at this point.
    if matches!(job_is, Job::Stays) {
        write("go", "");
        let there = next(&mut job).await;
        // On macOS heph waits `DRAIN_DEADLINE` for the end of a captured program's output, and then kills
        // what is left of the run. On a very busy machine the end can come later than that, even if no
        // process holds the output.
        let killed = matches!(place, Place::Captured) && cfg!(target_os = "macos") && given_up;
        if !(killed && there.is_none()) {
            assert_eq!(there.as_deref(), Some("there"), "{place:?}, {end:?}");
        }
    }
    assert_eq!(next(&mut job).await, None);
    drop((signals, terminal));
    (exit, went)
}

/// Which processes the end of a run ends. When heph stops a run, a captured program gets a SIGINT and two
/// seconds to end. A program in its caller's place is killed at once.
#[tokio::test(flavor = "multi_thread")]
async fn the_programs_of_a_run_that_ends() {
    use End::{Cancelled, CancelledAndDropped, Dropped, Exits};
    use Place::{Captured, Inherits, OnTerminal};
    use Went::{ByItself, Killed, KilledLate, Told};
    let exited = Some(Exit::Code(3));
    let killed = Some(Exit::Signal(9));
    let rows = [
        // heph does not look for processes that an exited program leaves behind. The job reads and writes
        // /dev/null here, because macOS kills a job that holds the run's output (`drain_with_deadline`).
        (Captured, LISTENS, Exits, (exited, ByItself), Job::Stays),
        (Captured, LISTENS, Cancelled, (None, Told), Job::Killed),
        (
            Captured,
            IGNORES,
            Cancelled,
            (None, KilledLate),
            Job::Killed,
        ),
        (Captured, LISTENS, Dropped, (None, Told), Job::Killed),
        (Captured, IGNORES, Dropped, (None, KilledLate), Job::Killed),
        (
            Captured,
            LISTENS,
            CancelledAndDropped,
            (None, Told),
            Job::Killed,
        ),
        // The program is in heph's own process group, so heph can kill only the program itself.
        (Inherits, LISTENS, Exits, (exited, ByItself), Job::Stays),
        (Inherits, LISTENS, Cancelled, (killed, Killed), Job::Stays),
        (Inherits, LISTENS, Dropped, (None, Killed), Job::Stays),
        // The kernel sends a SIGHUP when the program exits, which this job ignores.
        (OnTerminal, LISTENS, Exits, (exited, ByItself), Job::Stays),
        (
            OnTerminal,
            LISTENS,
            Cancelled,
            (killed, Killed),
            Job::Killed,
        ),
        (OnTerminal, LISTENS, Dropped, (None, Killed), Job::Killed),
    ];
    let rows = rows.map(|(place, trap, end, expected, job_is)| async move {
        let left = left(place, trap, end, job_is).await;
        assert_eq!(left, expected, "{place:?}, {trap:?}, {end:?}");
    });
    futures::future::join_all(rows).await;
}

/// Gives the input of a run a link of its own, `own`, which leads to `deep` beside it.
fn with_own_link(request: &mut ManagedRunRequest<'_, '_>) {
    let paths = ["a/plain", "a/linked/deep", "a/linked/own"].map(PathBuf::from);
    let input = request.inputs.first_mut().expect("the input");
    input.input.artifact.content = Arc::new(Staged(paths.to_vec()));
}

/// The same tree in a layout that a later heph could use. Every directory is elsewhere. What was a link of
/// heph is a directory, and the files that were in place are links of heph. The old tree is deleted.
fn laid_out_otherwise(request: &mut ManagedRunRequest<'_, '_>) {
    let root = request.request.tree_root_path.join("another");
    let (sandbox, store) = (root.join("deeper/box"), root.join("store"));
    let ws = sandbox.join("tree");
    std::fs::create_dir_all(ws.join("a/linked")).expect("a sandbox");
    std::fs::create_dir_all(&store).expect("a store");
    std::fs::write(ws.join("a/linked/deep"), "+").expect("a file");
    let program = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(ws.join("a/linked/deep"), program).expect("its mode");
    std::fs::write(store.join("1"), "x").expect("a file");
    symlink(store.join("1"), ws.join("a/plain")).expect("heph's link");
    symlink("deep", store.join("2")).expect("the input's link");
    symlink(store.join("2"), ws.join("a/linked/own")).expect("heph's link");

    std::fs::remove_dir_all(&request.sandbox_dir).expect("the other sandbox");
    std::fs::remove_dir_all(request.request.tree_root_path.join("stage")).expect("the stage");
    request.request.tree_root_path = root;
    request.request.sandbox_dir = sandbox.clone();
    request.sandbox_dir = sandbox;
    request.sandbox_pkg_dir = ws.join("a");
    let input = request.inputs.first_mut().expect("the input");
    input.unpack_root = ws.clone();
    request.sandbox_ws_dir = ws;
}

/// heph's own environment can have an entry `=x=v`. Its name `=x` cannot be given to a program. The program
/// runs without this entry, and gets the others.
#[tokio::test(flavor = "multi_thread")]
async fn a_variable_without_a_usable_name_fails_no_entrypoint() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("script");
    let script =
        "env | grep -q '^=' && exit 5; [ \"$PATH $kept\" = '/bin:/usr/bin a=b' ] && exit 3";
    std::fs::write(&file, script).expect("a file");
    let (_signals, relayed) = signal_channel();
    let env = [
        ("=x", "v"),
        ("PATH", "/bin:/usr/bin"),
        ("", "v"),
        ("kept", "a=b"),
    ];
    let options = RunOptions::default()
        .with_cwd(dir.path())
        .with_base_env(env.map(|(key, value)| (key.into(), value.into())).into())
        .with_stdio(RunStdio::Inherit(Foreground::new(relayed, Vec::new())));
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let token = StdCancellationToken::new();
    let target = "//a:script_attached";
    let ended = run_with(
        options,
        target,
        Some(&file),
        "x",
        &token,
        &mut stdout,
        &mut stderr,
    );
    let why = ended.await.map(drop).expect_err("it says 3");
    assert_eq!(process_exit(&why), Some(Exit::Code(3)), "{why:#}");
}

/// When the run returns, heph's sinks have every byte that the driver wrote, also what it did not flush.
///
/// The driver reads the same input wherever heph has put it, because heph tells the plugin where it is. A
/// plugin that guessed the place would break with a later heph that uses another layout. The driver sees a
/// link of the input as a link, and never sees a link that heph made.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_reads_its_input_and_writes_its_output() {
    type Edit = fn(&mut ManagedRunRequest<'_, '_>);
    let as_today: Edit = |request| {
        let stage = request.request.tree_root_path.join("stage");
        symlink("deep", stage.join("own")).expect("the input's link");
    };
    for (what, lay_out) in [("today", as_today), ("otherwise", laid_out_otherwise)] {
        let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
        let sinks = [&mut stdout, &mut stderr];
        let token = StdCancellationToken::new();
        let options = RunOptions::default();
        let done = run_edited(options, "//a:t", None, "x", &token, sinks, |request| {
            with_own_link(request);
            lay_out(request);
        });
        let done = done.await.expect(what);
        let lines: String = (0..100).map(|line| format!("line {line}\n")).collect();
        assert_eq!(String::from_utf8_lossy(&stdout.written), lines, "{what}");
        assert_eq!(stderr.written, b"the last words", "{what}");
        let [artifact] = &done.artifacts[..] else {
            panic!("{what}: {} artifacts", done.artifacts.len());
        };
        let Output::Raw(raw) = &artifact.content else {
            panic!("{what}: not the plugin's content");
        };
        let data = String::from_utf8_lossy(&raw.data);
        // The `*` marks the file that can be executed.
        let expected = "in:a/linked/deep*+a/linked/own->deep a/plainx";
        assert_eq!(data, expected, "{what}");
    }
}

/// If a link of heph leads into a stage that is gone, the run fails, and the error says what is missing. If
/// heph took it for a link of the input, the plugin would find nothing there and could not say why.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_stage_is_gone_does_not_start() {
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let token = StdCancellationToken::new();
    let mut stage = None;
    let ended = run_edited(
        RunOptions::default(),
        "//a:runs",
        None,
        "x",
        &token,
        [&mut stdout, &mut stderr],
        |request| {
            let link = request.sandbox_pkg_dir.join("linked");
            let at = std::fs::read_link(link).expect("heph's link");
            std::fs::remove_dir_all(&at).expect("the stage goes");
            stage = Some(at);
        },
    );
    let why = format!("{:#}", ended.await.map(drop).expect_err("no input"));
    let stage = stage.expect("a stage").display().to_string();
    let expected = format!("the input from //a:dep: looking at {stage}: ");
    assert!(why.starts_with(&expected), "{why}");
    assert!(stdout.written.is_empty(), "the plugin has run");
}

/// When a sink of heph fails, the plugin is not at fault. The run passes, and the other stream is complete.
#[tokio::test(flavor = "multi_thread")]
async fn a_sink_that_fails_fails_nothing_else() {
    let mut stdout = Sink {
        fails: true,
        ..Default::default()
    };
    let mut stderr = Sink::default();
    ran("x", &mut stdout, &mut stderr).await.expect("a run");
    assert_eq!(stderr.written, b"the last words");
}

/// Runs `target`, whose output is an archive with `files`.
async fn packs(target: &str, files: &[&str]) -> anyhow::Result<ManagedRunResponse> {
    let mut packer = hcore::hartifactcontent::tar::TarPacker::new();
    for file in files {
        packer.create_raw(b"x".to_vec(), *file, false);
    }
    let mut archive = Vec::new();
    packer.pack(&mut archive).expect("an archive");
    let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
    let token = StdCancellationToken::new();
    let put = |request: &mut ManagedRunRequest<'_, '_>| {
        std::fs::write(request.sandbox_dir.join("own.tar"), archive).expect("an archive");
    };
    let sinks = [&mut stdout, &mut stderr];
    run_edited(Default::default(), target, None, "x", &token, sinks, put).await
}

/// An archive that breaks heph's rules for archives fails its run, whether or not the plugin sent a hash.
/// The error names the plugin and the bad entry. The tests of the rules themselves are in `tar_check` of
/// `hcore`.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_that_readers_could_disagree_on_is_refused() {
    for (target, hash) in [("//a:packs", None), ("//a:packs_with_hash", Some("h1"))] {
        let done = packs(target, &["a/f", "a/g"]).await.expect("a good one");
        let [artifact] = &done.artifacts[..] else {
            panic!("{} artifacts", done.artifacts.len());
        };
        match hash {
            Some(hash) => assert_eq!(artifact.hashout, hash),
            None => assert!(!artifact.hashout.is_empty()),
        }
        for (files, expected) in [
            (["a/f", "a/f"], "the entry \"a/f\" is there twice"),
            (["a/f", "a/f/g"], "the entry \"a/f/g\" is below \"a/f\""),
        ] {
            let why = packs(target, &files).await.err().expect("a bad one");
            let why = without_name("drives", "plugin `drives`: ", &format!("{why:#}"));
            let says = "driver `reads` answered `run` with what heph does not take: the artifact \
                        \"packed\"";
            assert!(why.starts_with(says), "{why}");
            assert!(why.contains(expected), "{why}");
        }
    }
}

/// A failed run can leave a bad archive. heph then drops the archive and keeps the error of the run.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_run_keeps_its_error_and_not_a_bad_archive() {
    for (files, kept) in [(["a/f", "a/g"], 1), (["a/f", "a/f"], 0)] {
        let why = packs("//a:packs_and_fails", &files).await;
        let why = why.err().expect("a failure");
        assert_eq!(process_exit(&why), Some(Exit::Code(3)));
        let left = hplugin::error::failure_artifacts(&why).map_or(0, |all| all.0.len());
        assert_eq!(left, kept, "{files:?}");
    }
}

/// When the plugin sends no hash, heph makes one from the content alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_output_without_a_hash_gets_that_of_its_content() {
    let mut hashes = Vec::new();
    for text in ["x", "x", "y"] {
        let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
        let artifact = ran(text, &mut stdout, &mut stderr).await.expect("a run");
        hashes.push(artifact.hashout);
    }
    assert!(!hashes[0].is_empty());
    assert_eq!(hashes[0], hashes[1]);
    assert_ne!(hashes[0], hashes[2]);
}
