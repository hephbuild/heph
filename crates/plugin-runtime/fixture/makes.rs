//! The fixture's driver for an engine, which `tests/library/engine.rs` builds with. An output is what
//! the target `says`, and then what its deps have.

use super::write;
use anyhow::Context as _;
use hcore::hartifactcontent::WalkEntryKind;
use hcore::hartifactcontent::tar::TarPacker;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hmodel::htaddr::parse_addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::outputartifact::{Content, ContentPath, ContentRaw, OutputArtifact, Type};
use hplugin::driver::targetdef::{
    CacheConfig, FailureOutput, Input, InputMode, InputOrigin, Output, TargetDef, path,
};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverField,
    DriverSchema, ParseRequest, ParseResponse, RunClock, RunRequest, TargetAddr, Timeout,
};
use hplugin::error::{CancelledError, Exit, ProcessFailed, with_run_exit};
use hproc::proc_exec::{Spec, StdioSpec};
use plugin_sdk::foreground::{PathPolicy, RunnerRef};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;

pub(super) struct Makes {
    pub name: &'static str,
    /// It says when its runs' process starts and ends.
    pub clocked: bool,
}

/// How long a target of a `clocked` driver may take, and something that takes longer.
const TIMEOUT: Duration = Duration::from_millis(300);
const LONGER: Duration = Duration::from_millis(700);

/// What a run of a `clocked` driver does before all else, by its target's name.
async fn on_the_clock(name: &str, clock: &RunClock) {
    match name {
        // Before its process and after it, and there without a pause in which anything else could run.
        "is_slow_around" => {
            tokio::time::sleep(LONGER).await;
            clock.start();
            clock.stop();
            std::thread::sleep(LONGER);
            // Neither counts any more.
            clock.start();
            tokio::time::sleep(LONGER).await;
        }
        "never_starts" => tokio::time::sleep(LONGER).await,
        "times_out" => {
            tokio::time::sleep(LONGER).await;
            clock.start();
        }
        "holds_on" => {
            clock.start();
            std::future::pending().await
        }
        _ => {}
    }
}

/// What a target may say: its text, the targets it needs, something that only its key has, the file that
/// each run is noted in, which its key has not, and the files of its output, where that is not one with
/// its name. Each of those has the text and its own path.
/// One with a `runner` has the environment that a program gets there, and `says` is its tools' directory.
const OPTIONS: [&str; 6] = ["says", "needs", "keyed_by", "file", "at", "runner"];

/// What `env` shows in the exec runner `runner`. `says` is what the driver says of `PATH`: a word is a
/// tool's directory, `+…` one for the end, and `?…` the fallback, which may be empty.
async fn environment(
    request: &RunRequest<'_, '_>,
    runner: &str,
    says: &str,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<String> {
    let name = &*request.target.addr.name;
    let runner = match name {
        "undeclared" | "undeclared_passes" => "//a:other",
        _ => runner,
    };
    let spec = Spec {
        program: "/usr/bin/env".into(),
        args: Vec::new(),
        env: vec![("OWN".into(), "own".into())],
        cwd: request.sandbox_dir.clone(),
        stdin: StdioSpec::Null,
        stdout: StdioSpec::Piped,
        stderr: StdioSpec::Null,
        setsid: true,
        ctty: false,
    };
    let mut path = PathPolicy::default();
    for word in says.split_whitespace() {
        if let Some(last) = word.strip_prefix('+') {
            path.suffix.push(last.into());
        } else if let Some(fallback) = word.strip_prefix('?') {
            path.fallback = Some(fallback.into());
        } else {
            path.prefix.push(word.into());
        }
    }
    let runner = parse_addr(runner)?.into();
    let runner = RunnerRef::target(request.run_id, &runner);
    let ran = match hexecrunner::output_with_path(runner, spec, &path, token).await {
        Err(_) if name == "undeclared_passes" => return Ok("passed".to_owned()),
        ran => ran?,
    };
    anyhow::ensure!(ran.status.success(), "env: {}", ran.status);
    Ok(String::from_utf8(ran.stdout)?)
}

/// The files of the output of the target `name`, with `at` for the option.
fn files(at: &str, name: &str) -> impl Iterator<Item = String> {
    let own = at.is_empty().then(|| format!("a/{name}"));
    let at = at.split_whitespace().map(str::to_owned);
    own.into_iter().chain(at.collect::<Vec<_>>())
}

/// How a run fails that is named so, once it has written its report and its log.
fn failure(name: &str, says: &str) -> Option<anyhow::Error> {
    let exited = || ProcessFailed::new("exit status: 3", Some(Exit::Code(3)));
    Some(match name {
        "exits" => exited().into(),
        "quotes" => anyhow::Error::msg(says.to_owned()),
        // With another program's exit, and not the target's.
        "asks_another" => with_run_exit(exited().into(), None),
        // Two wait for heph to want them to stop. Nobody asks the third.
        "stops" | "times_out" | "gives_up" => CancelledError.into(),
        _ => return None,
    })
}

#[async_trait::async_trait]
impl ManagedDriver for Makes {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = self.name.to_owned();
        Ok(ConfigResponse { name })
    }

    fn arms_run_clock(&self) -> bool {
        self.clocked
    }

    fn schema(&self) -> DriverSchema {
        let field = |name: &str| DriverField {
            name: name.to_owned(),
            ty: ParamType::String,
            doc: String::new(),
            required: false,
            deferred: false,
        };
        DriverSchema {
            fields: OPTIONS.map(field).to_vec(),
            accepts_deferred: false,
        }
    }

    async fn parse(
        &self,
        request: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = request.target_spec;
        let [says, needs, keyed_by, file, at, runner] =
            OPTIONS.map(|name| match spec.config.get(name) {
                Some(Value::String(text)) => text.clone(),
                _ => String::new(),
            });
        let mut inputs = Vec::new();
        if !runner.is_empty() {
            inputs.push(Input {
                r#ref: parse_addr(&runner)?.into(),
                mode: InputMode::Standard,
                origin_id: "its runner".to_owned(),
                annotations: Default::default(),
                hashed: true,
                runtime: false,
                origin: InputOrigin::Runner,
                dep_name: String::new(),
            });
        }
        // `lib=//a:dep` is a dep with the name `lib`.
        for (nth, needs) in needs.split_whitespace().enumerate() {
            let (named, needs) = match needs.split_once('=') {
                Some((name, needs)) if !name.contains('/') => (name, needs),
                _ => ("", needs),
            };
            inputs.push(Input {
                r#ref: TargetAddr::parse(needs, &PkgBuf::from(""))?,
                mode: InputMode::Standard,
                origin_id: format!("dep{nth}"),
                annotations: Default::default(),
                hashed: true,
                runtime: true,
                origin: InputOrigin::Deps,
                dep_name: named.to_owned(),
            });
        }
        let timeout = match &*spec.addr.name {
            _ if self.clocked => Some(Timeout::new(TIMEOUT)?),
            "times_out" => Some(Timeout::new(Duration::from_millis(100))?),
            _ => None,
        };
        // Its output is a source, which it corrects. heph collects that one.
        let fixes = spec.addr.name == "fixes";
        let write_on_failure = true;
        let codegen_tree = match fixes {
            true => path::CodegenMode::InPlace { write_on_failure },
            false => path::CodegenMode::None,
        };
        // It never runs: its inputs stand in for it.
        let transparent = spec.addr.name.starts_with("group");
        let target_def = TargetDef {
            transparent,
            strict_references: spec.addr.name.starts_with("strict"),
            timeout,
            failure_outputs: vec![FailureOutput {
                group: String::new(),
                paths: vec![path::Content::FilePath("a/report".to_owned())],
            }],
            addr: spec.addr.clone(),
            hash: serde_json::to_vec(&(&says, &needs, &keyed_by, &at))?,
            raw_def: Arc::new(serde_json::json!({
                "says": says, "file": file, "at": at, "runner": runner
            })),
            inputs,
            // The run hands them over itself.
            outputs: vec![Output {
                group: String::new(),
                paths: files(&at, &spec.addr.name)
                    .map(|file| path::Path {
                        content: path::Content::FilePath(file),
                        codegen_tree: codegen_tree.clone(),
                        collect: fixes,
                    })
                    .collect(),
            }],
            cache: CacheConfig {
                enabled: true,
                remote_enabled: false,
                history: 1,
                max_age_local: None,
                dependents_key: Default::default(),
            },
            ..Default::default()
        };
        Ok(ParseResponse { target_def })
    }

    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let mut target_def = request.target_def;
        // Only what `parse` says of it counts.
        target_def.strict_references = !target_def.strict_references;
        // A driver that has its inputs' names in its hash, once heph has sent them back to it.
        for input in &target_def.inputs {
            target_def.hash.extend(input.dep_name.bytes());
        }
        Ok(ApplyTransitiveResponse { target_def })
    }

    async fn run<'a, 'io>(
        &self,
        request: ManagedRunRequest<'a, 'io>,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = request.request.target;
        let own = serde_json::to_value(def.raw_def)?;
        let own = |name: &str| own.get(name)?.as_str().map(str::to_owned);
        let name = &def.addr.name;
        let file = own("file").context("no file")?;
        write(Path::new(&file), &format!("{name} "));
        if self.clocked {
            on_the_clock(name, &request.request.clock).await;
        }
        // What it says is the script to run.
        if name.starts_with("script") {
            let script = own("says").map(PathBuf::from);
            return super::run::captured(request.request, script, token).await;
        }
        // What it says is the code that it exits with, once it has written its output.
        if name == "fixes" {
            for file in files(&own("at").unwrap_or_default(), name) {
                let file = request.sandbox_ws_dir.join(file);
                std::fs::create_dir_all(file.parent().context("no directory")?)?;
                std::fs::write(file, "fixed")?;
            }
            let code = own("says").context("no code")?.parse()?;
            return Err(ProcessFailed::new("it found some", Some(Exit::Code(code))).into());
        }
        // Its first run does not end by itself, and prints all the time.
        if name == "prints" && std::fs::read_to_string(&file)? == "prints " {
            let stdout = request.request.stdout.context("no stdout")?;
            stdout.write_all(b"a line\n").await?;
            write(Path::new(&file), "printed ");
            loop {
                stdout.write_all(b"a line\n").await?;
            }
        }
        if let Some(why) = failure(name, &own("says").unwrap_or_default()) {
            std::fs::create_dir_all(&request.sandbox_pkg_dir)?;
            std::fs::write(request.sandbox_pkg_dir.join("report"), "a report")?;
            let stdout = request.request.stdout.context("no stdout")?;
            stdout.write_all(b"the log").await?;
            if matches!(&**name, "stops" | "times_out") {
                token.cancelled().await;
            }
            return Err(why);
        }
        let mut text = own("says").context("nothing to say")?;
        let runner = own("runner").unwrap_or_default();
        // Those ask for one that no input names, also where the target has none.
        if !runner.is_empty() || name.starts_with("undeclared") {
            let ran = environment(&request.request, &runner, &text, token).await;
            if let ("hears", Err(why)) = (&**name, &ran) {
                write(Path::new(&file), &format!("{why:#}"));
            }
            text = ran?;
        }
        for input in &request.inputs {
            for entry in input.input.artifact.content.walk()? {
                if let WalkEntryKind::File { mut data, .. } = entry?.kind {
                    data.read_to_string(&mut text)?;
                }
            }
        }
        let at = own("at").unwrap_or_default();
        let content = if at.is_empty() {
            Content::Raw(ContentRaw {
                data: text.into_bytes(),
                path: format!("a/{name}"),
                x: false,
            })
        } else {
            let mut packer = TarPacker::new();
            for file in files(&at, name) {
                packer.create_raw(format!("{text}{file};").into_bytes(), file, false);
            }
            let path = request.sandbox_dir.join("made.tar");
            packer.pack(std::fs::File::create(&path)?)?;
            Content::TarPath(ContentPath {
                path: path.to_str().context("a path")?.to_owned(),
                owned: false,
            })
        };
        // Without a hash: heph has to see to that.
        let made = OutputArtifact {
            group: String::new(),
            name: "made".to_owned(),
            r#type: Type::Output,
            content,
            hashout: String::new(),
        };
        Ok(ManagedRunResponse {
            artifacts: vec![made],
            host_paths: Vec::new(),
        })
    }
}
