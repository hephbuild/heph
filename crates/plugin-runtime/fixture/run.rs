//! A run of the fixture's driver, which `tests/library/runs.rs` starts.

use super::heard;
use anyhow::Context as _;
use hcore::hartifactcontent::{WalkEntry, WalkEntryKind};
use hcore::hasync::{Cancellable, StdCancellationToken};
use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse, single_dep_file};
use hdriver_support::run_log::{RunLog, Streams};
use hexecrunner::{SpecRewrite, prepare_command};
use hplugin::diagnostic::{Diagnostic, Stage};
use hplugin::driver::outputartifact::{Content, ContentPath, ContentRaw, OutputArtifact, Type};
use hplugin::driver::targetdef::InputOrigin;
use hplugin::driver::{
    Deferred, NetworkCheck, NetworkCheckRequest, PtyStdio, RunRequest, RunStdio, SourceMap,
};
use hplugin::error::{CancelledError, Exit, ProcessFailed, with_failure_artifacts, with_run_exit};
use hproc::proc_exec::{Spec, StdioSpec};
use plugin_sdk::foreground::{ForegroundCommand, PathPolicy, RunnerRef, spawn_foreground};
use plugin_sdk::network::run_helper;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// How a run fails that is named so.
fn failure(name: &str) -> Option<anyhow::Error> {
    let exited = |exit: Exit| anyhow::Error::new(ProcessFailed::new(exit.to_string(), Some(exit)));
    Some(match name {
        "is_killed" => exited(Exit::Signal(9)),
        // Another program that the driver ran, and not the target's.
        "asks_another" => with_run_exit(exited(Exit::Code(3)).context("asking git"), None),
        // The diagnostic is what crosses of the error, and the process below it only as text.
        "finds" => exited(Exit::Code(4)).context(Diagnostic::new(Stage::Run, "found 2 issues")),
        "keeps" => {
            let kept = |name: &str, r#type| OutputArtifact {
                group: String::new(),
                name: name.to_owned(),
                r#type,
                content: Content::Raw(ContentRaw {
                    data: format!("of {name}").into_bytes(),
                    path: name.to_owned(),
                    x: false,
                }),
                hashout: String::new(),
            };
            let all = vec![kept("log.txt", Type::Log), kept("report.xml", Type::Output)];
            with_failure_artifacts(exited(Exit::Code(1)), all)
        }
        _ => return None,
    })
}

/// The one output, which is `text`.
fn handed(text: String) -> ManagedRunResponse {
    ManagedRunResponse {
        artifacts: vec![OutputArtifact {
            group: String::new(),
            name: "own".to_owned(),
            r#type: Type::Output,
            content: Content::Raw(ContentRaw {
                data: text.into_bytes(),
                path: "a/out".to_owned(),
                x: false,
            }),
            hashout: String::new(),
        }],
        host_paths: Vec::new(),
    }
}

/// The archive that the test has put beside the workspace, with a hash if the run is named so.
fn packed(request: &ManagedRunRequest<'_, '_>) -> anyhow::Result<Vec<OutputArtifact>> {
    let archive = request.sandbox_dir.join("own.tar");
    let hashed = request.request.target.addr.name == "packs_with_hash";
    Ok(vec![OutputArtifact {
        group: String::new(),
        name: "packed".to_owned(),
        r#type: Type::Output,
        content: Content::TarPath(ContentPath::borrowed(archive.to_str().context("a path")?)),
        hashout: if hashed { "h1" } else { "" }.to_owned(),
    }])
}

/// What the run named so says of its request, if it is one of those.
fn told(request: &ManagedRunRequest<'_, '_>) -> anyhow::Result<Option<String>> {
    Ok(Some(match &*request.request.target.addr.name {
        "resolves" => {
            let option = Deferred::new("k=${read://a:b} $$ ${HOME:-x} -j${resource:cpu}");
            request.request.resolve(&option)?.into_owned()
        }
        "lists" => {
            let ws = &request.sandbox_ws_dir;
            let mut said = String::new();
            for input in &request.inputs {
                let paths = match input.listed_paths() {
                    Ok(paths) => paths,
                    Err(why) => {
                        writeln!(said, "refused: {why:#}")?;
                        continue;
                    }
                };
                let from = input.input.source_addr.format();
                let mut names = Vec::with_capacity(paths.len());
                for path in &paths {
                    names.push(path.strip_prefix(ws)?.display().to_string());
                }
                names.sort_unstable();
                writeln!(said, "{from}: {}", names.join(" "))?;
            }
            for origin in ["dep", "other"] {
                let one = single_dep_file(&request.inputs, origin)?.single_file();
                let one = one.map(|path| std::fs::read_to_string(&path));
                match one {
                    Ok(text) => writeln!(said, "{origin} is {}", text?)?,
                    Err(why) => writeln!(said, "{origin}: {why:#}")?,
                }
            }
            said
        }
        "walks" => {
            let mut said = String::new();
            for input in &request.inputs {
                writeln!(said, "{}", input.input.source_addr.format())?;
                for entry in input.input.artifact.content.walk()? {
                    let WalkEntry { path, kind } = entry?;
                    write!(said, "{} ", path.display())?;
                    match kind {
                        WalkEntryKind::File { mut data, .. } => {
                            data.read_to_string(&mut said)?;
                        }
                        WalkEntryKind::Symlink { target } => {
                            write!(said, "-> {}", target.display())?;
                        }
                    }
                    writeln!(said)?;
                }
            }
            said
        }
        "maps" => match plugin_sdk::source_map(&request.request)? {
            None => anyhow::bail!("not over the plugin protocol"),
            Some(map) if request.request.source_map == SourceMap::Sent(None) => {
                anyhow::ensure!(map.is_empty(), "of no source map: {map:?}");
                "no source map".to_owned()
            }
            Some(map) => {
                let mut said = String::new();
                for (path, from) in map {
                    writeln!(said, "{}: {}", path.display(), from.format())?;
                }
                said
            }
        },
        _ => return Ok(None),
    }))
}

/// Says its process to `$0.pid`, repeats a line of its input, says that to `$0`, and ends when it is told
/// to.
const PROGRAM: &str = "trap 'echo told; exit 3' TERM; printf $$ > \"$0.pid\"; read -r line; \
    echo \"out: $line\"; echo \"err: $line\" >&2; printf begun > \"$0\"; \
    while :; do sleep 0.01; done";

/// Runs the script in `file` and reads its output, as a driver of a build tool does.
pub(super) async fn captured(
    mut request: RunRequest<'_, '_>,
    file: Option<PathBuf>,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<ManagedRunResponse> {
    let spec = Spec {
        program: "/bin/sh".into(),
        args: vec![file.context("no file")?.into_os_string()],
        env: vec![("PATH".into(), "/bin:/usr/bin".into())],
        cwd: request.sandbox_dir.clone(),
        stdin: StdioSpec::Null,
        stdout: StdioSpec::Piped,
        stderr: StdioSpec::Piped,
        setsid: true,
        ctty: false,
    };
    let mut log = RunLog::from_request(&mut request, "log.txt");
    let ended = log.output(RunnerRef::local(), spec, Streams::BOTH, token);
    Err(ProcessFailed::from_status(ended.await?.status).into())
}

/// Starts heph's helper in the target's runner, if it has one, or answers as the target's name says.
pub(super) async fn check(
    request: NetworkCheckRequest<'_>,
    token: &(dyn Cancellable + Send + Sync),
) -> NetworkCheck {
    let name = &*request.target.addr.name;
    if name == "connects_itself" {
        return NetworkCheck::FromHeph;
    }
    let mut inputs = request.target.inputs.iter();
    let runner = inputs.find(|input| input.origin == InputOrigin::Runner);
    let runner = match runner {
        Some(runner) => RunnerRef::target(request.run_id, &runner.r#ref),
        None => RunnerRef::local(),
    };
    let mut env = vec![("PATH".into(), "/bin:/usr/bin".into())];
    let bundle = request.ca_bundle.into_iter();
    env.extend(bundle.map(|file| ("SSL_CERT_FILE".into(), file.into())));
    let unset = ["TOKEN".to_owned()].into();
    let cwd = request.sandbox_dir;
    let answer = run_helper(runner, request.helper, cwd, env, unset, token).await;
    if name == "hides_its_runner" {
        return NetworkCheck::FromHeph;
    }
    answer
}

/// Hands on the text that a program reads from the file of CAs that heph gives the run, or `no bundle`.
async fn trusts(
    mut request: RunRequest<'_, '_>,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<ManagedRunResponse> {
    let mut env = vec![("PATH".into(), "/bin:/usr/bin".into())];
    env.extend(
        request
            .ca_bundle
            .take()
            .map(|file| ("SSL_CERT_FILE".into(), file.into())),
    );
    let script = "if [ -n \"${SSL_CERT_FILE+set}\" ]; then cat \"$SSL_CERT_FILE\"; \
                  else printf 'no bundle'; fi";
    let spec = Spec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        env,
        cwd: request.sandbox_dir.clone(),
        stdin: StdioSpec::Null,
        stdout: StdioSpec::Piped,
        stderr: StdioSpec::Piped,
        setsid: true,
        ctty: false,
    };
    let mut log = RunLog::from_request(&mut request, "log.txt");
    let ended = log.output(RunnerRef::local(), spec, Streams::STDERR, token);
    let ended = ended.await?;
    anyhow::ensure!(ended.status.success(), "the program cannot read its CAs");
    Ok(handed(String::from_utf8(ended.stdout)?))
}

/// Runs [`PROGRAM`], or the script in `file`, in the caller's place, as a driver of an entrypoint does.
/// After the former it waits for `file` with the extension `heard`.
async fn attached(
    request: RunRequest<'_, '_>,
    file: Option<PathBuf>,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<ManagedRunResponse> {
    let streams = [
        request.stdin.is_some(),
        request.stdout.is_some(),
        request.stderr.is_some(),
        request.log_capture,
    ];
    anyhow::ensure!(streams == [false; 4], "it has streams to copy: {streams:?}");
    let name = &request.target.addr.name;
    let options = request.options;
    let file = file.context("no file")?;
    let heard = file.with_extension("heard");
    let file = file.into_os_string();
    let args = match (name.as_str(), &options.stdio) {
        ("script_attached", _) => vec![file],
        (_, RunStdio::Pty(_)) => vec!["-c".into(), ON_TERMINAL.into()],
        _ => vec!["-c".into(), PROGRAM.into(), file],
    };
    let command = ForegroundCommand::new(
        "/bin/sh",
        args,
        options.base_env.context("no environment")?,
        options.cwd.context("no directory")?,
    );
    let foreground = match options.stdio {
        RunStdio::Inherit(foreground) => foreground,
        RunStdio::Pty(pty) => {
            return on_terminal(pty, command, name == "panics_attached", token).await;
        }
        RunStdio::Captured | _ => anyhow::bail!("not in the caller's place"),
    };
    let command = command.with_foreground(&foreground);
    let path = PathPolicy::default();
    let (child, _) = spawn_foreground(RunnerRef::local(), command, &path, token).await?;
    let child = child.context("starting the program")?;
    let exit = child.wait(foreground.signals, token).await?;
    if name == "attached" {
        // It has more to do, and heph hears of the program's end meanwhile.
        while !heard.exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    Err(ProcessFailed::new(exit.to_string(), Some(exit)).into())
}

/// Says its process and the size of its terminal, each size that this changes to, and that it was told
/// to end.
///
/// It passes its time busy, as a `sleep` now and then would keep it from stopping. dash starts one with
/// `vfork`, and Linux stops nobody who waits in that. If the SIGSTOP for the group comes then, it stops the
/// child before its `exec`, and the shell waits for that, so nobody hears of a stop and nothing goes on.
const ON_TERMINAL: &str = "trap 'stty size' WINCH; trap 'echo told; exit 3' TERM; \
    echo \"$$ $(stty size)\"; while :; do :; done";

/// Runs `command` on a terminal. One that `panics` does so beside the program, at its first signal.
async fn on_terminal(
    pty: PtyStdio,
    command: ForegroundCommand,
    panics: bool,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<ManagedRunResponse> {
    let mut foreground = pty.foreground;
    let command = command.with_foreground(&foreground).with_slave(pty.slave);
    let path = PathPolicy::default();
    let (child, _) = spawn_foreground(RunnerRef::local(), command, &path, token).await?;
    let child = child.context("starting the program")?;
    if panics {
        foreground.signals.recv().await;
        panic!("a panic beside a program");
    }
    let ended = child.wait_pty(foreground.signals, pty.stops, pty.continues, token);
    let exit = ended.await?;
    Err(ProcessFailed::new(exit.to_string(), Some(exit)).into())
}

/// Uses each thing that heph lends to a run after heph has let go of the run.
fn after_it(request: RunRequest<'_, '_>, file: &Path) -> anyhow::Result<ManagedRunResponse> {
    let stdin = request.stdin.context("no input")?;
    let stdout = request.stdout.context("no stdout")?;
    let stderr = request.stderr.context("no stderr")?;
    let runner = request.target.inputs().find(|input| input.is_runner);
    let runner = runner.context("no runner")?.r#ref;
    let command = SpecRewrite {
        program: "/bin/tool".into(),
        args: Vec::new(),
        env: Vec::new(),
        cwd: "/".into(),
    };
    // The run's own is cancelled by now.
    let token = StdCancellationToken::new();
    let writes = async |to: &mut (dyn AsyncWrite + Send + Sync + Unpin)| {
        to.write_all(b"late").await?;
        anyhow::Ok(to.flush().await?)
    };
    super::after_it(file, || {
        vec![
            heard(writes(stdout)),
            heard(writes(stderr)),
            heard(async { Ok(stdin.read(&mut [0; 8]).await?) }),
            heard(async {
                let run = request.run_id;
                let path = PathPolicy::default();
                let command = prepare_command(run, runner, command, &path, false, &token).await?;
                Ok(command.program)
            }),
        ]
    });
    Ok(handed(String::new()))
}

/// Hands on what is in its inputs' files, after its standard input, and says so on both streams.
pub(super) async fn run(
    request: ManagedRunRequest<'_, '_>,
    file: Option<PathBuf>,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<ManagedRunResponse> {
    let name = &request.request.target.addr.name;
    if let Some(why) = failure(name) {
        return Err(why);
    }
    match name.as_str() {
        "attached" | "panics_attached" | "script_attached" => {
            return attached(request.request, file, token).await;
        }
        "asks_after_it" => return after_it(request.request, &file.context("no file")?),
        "script" => return captured(request.request, file, token).await,
        "trusts" => return trusts(request.request, token).await,
        // Whatever comes of what it wrote, only its own drop ends it.
        "waits_for_its_output" => {
            let _last = super::Last(file.context("no file")?, "ended");
            let stdout = request.request.stdout.context("no stdout")?;
            stdout.write_all(b"out").await?;
            let _refused = stdout.flush().await;
            return std::future::pending().await;
        }
        // Prints for as long as it may, as a tool does, and then its last words.
        "prints_until_stopped" => {
            let file = file.context("no file")?;
            let stdout = request.request.stdout.context("no stdout")?;
            let mut lines = 0_usize;
            let prints = async {
                loop {
                    let line = format!("line {lines}\n");
                    if let Err(why) = stdout.write_all(line.as_bytes()).await {
                        return why;
                    }
                    lines += 1;
                }
            };
            tokio::select! {
                why = prints => return Err(why.into()),
                () = token.cancelled() => {}
            }
            let timed_out = token.timed_out();
            super::write(&file, &format!("{lines} lines, timed out: {timed_out}"));
            stdout.write_all(b"the last words").await?;
            return Err(CancelledError.into());
        }
        // Its thread waits, so no drop reaches it.
        "blocks_for_its_output" => {
            let _last = super::Last(file.context("no file")?, "ended");
            let stdout = request.request.stdout.context("no stdout")?;
            stdout.write_all(b"out").await?;
            let here = tokio::runtime::Handle::current();
            tokio::task::block_in_place(|| here.block_on(stdout.flush()))?;
            return Ok(handed(String::new()));
        }
        "packs" | "packs_with_hash" => {
            return Ok(ManagedRunResponse {
                artifacts: packed(&request)?,
                host_paths: Vec::new(),
            });
        }
        "packs_and_fails" => {
            let exit = Exit::Code(3);
            let failed = ProcessFailed::new(exit.to_string(), Some(exit)).into();
            return Err(with_failure_artifacts(failed, packed(&request)?));
        }
        _ => {}
    }
    if let Some(text) = told(&request)? {
        return Ok(handed(text));
    }
    let mut read = String::new();
    let stdin = request.request.stdin.context("no input")?;
    stdin.read_to_string(&mut read).await?;
    for input in &request.inputs {
        for entry in input.input.artifact.content.walk()? {
            let entry = entry?;
            read.push_str(entry.path.to_str().context("a name")?);
            match entry.kind {
                WalkEntryKind::File { mut data, x, .. } => {
                    read.push_str(if x { "*" } else { "" });
                    data.read_to_string(&mut read)?;
                }
                WalkEntryKind::Symlink { target } => {
                    write!(read, "->{} ", target.display())?;
                }
            }
            // And where a program of the driver finds it.
            let at = input.unpack_root.join(&entry.path);
            let in_ws = at.strip_prefix(&request.sandbox_ws_dir)?;
            anyhow::ensure!(in_ws == entry.path, "{} is elsewhere", at.display());
            at.symlink_metadata().context("an input's file")?;
        }
    }
    let here = request.sandbox_pkg_dir.join("plain");
    here.metadata().context("a file of the package")?;
    let stdout = request.request.stdout.context("no stdout")?;
    for line in 0..100 {
        stdout
            .write_all(format!("line {line}\n").as_bytes())
            .await?;
    }
    // Not flushed: whoever called this has to.
    let stderr = request.request.stderr.context("no stderr")?;
    stderr.write_all(b"the last words").await?;
    Ok(handed(read))
}
