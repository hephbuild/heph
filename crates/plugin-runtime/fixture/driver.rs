//! The fixture's driver, which `tests/library/drivers.rs` asks. It does what the target's name says.

use super::{Last, run, write};
use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hmodel::htaddr::parse_addr;
use hplugin::diagnostic::{Diagnostic, Stage};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{
    DependentsKey, FailureOutput, Input, InputMode, InputOrigin, Output, TargetDef,
};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverField,
    DriverSchema, NetworkCheck, NetworkCheckRequest, ParseRequest, ParseResponse, TargetAddr,
};
use hplugin::error::{CancelledError, CycleError, Exit, ProcessFailed};
use hplugin::provider::TargetSpec;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub(super) struct Reads;

/// What either op does before it answers. `file` is what the tests look at: the option of a spec, or
/// what a def says itself.
async fn begin(
    name: &str,
    file: Option<PathBuf>,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<()> {
    let file = || file.clone().context("no file");
    match name {
        "fails" => Err(anyhow::anyhow!("no such option").context("reading the options")),
        "is_diagnosed" => {
            let mut said = Diagnostic::new(Stage::Run, "bad option");
            said.plugin = Some("another".to_owned());
            Err(anyhow::Error::new(said).context("reading the options"))
        }
        "exits" => Err(ProcessFailed::new("exit status: 3", Some(Exit::Code(3))).into()),
        "is_in_a_cycle" => Err(CycleError { path: Vec::new() }.into()),
        "panics" => panic!("a panic in a driver"),
        // Nobody asked it to.
        "gives_up" => Err(anyhow::Error::new(CancelledError).context("giving up")),
        "stops" => {
            write(&file()?, "begun");
            token.cancelled().await;
            let why = format!("timed out: {}", token.timed_out());
            Err(anyhow::Error::new(CancelledError).context(why))
        }
        // In the middle of a poll when heph drops the call. What it has started beside itself speaks
        // once the call is gone.
        "looks_at_its_token" => {
            let (gone, is_gone) = tokio::sync::oneshot::channel::<()>();
            let (beside, told) = (file()?, token.clone_arc());
            tokio::spawn(async move {
                told.cancelled().await;
                let _dropped = is_gone.await;
                write(&beside, ", and what is beside it is told");
            });
            let _gone = gone;
            let _last = Last(file()?, ", dropped");
            write(&file()?, "begun");
            while !token.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            write(&file()?, ", sees it");
            token.cancelled().await;
            write(&file()?, ", goes on");
            Ok(())
        }
        // No drop reaches it where it waits.
        "blocks_on_its_token" => {
            let _last = Last(file()?, ", dropped");
            write(&file()?, "begun");
            let here = tokio::runtime::Handle::current();
            tokio::task::block_in_place(|| here.block_on(token.cancelled()));
            write(&file()?, ", told");
            tokio::task::yield_now().await;
            write(&file()?, ", goes on");
            Ok(())
        }
        // Never ends, and writes when it is dropped.
        "ticks" => {
            let _last = Last(file()?, " dropped");
            write(&file()?, "begun");
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        _ => Ok(()),
    }
}

/// The file that a def names.
fn file(own: &serde_json::Value) -> Option<PathBuf> {
    own.get("file")?.as_str().map(Into::into)
}

/// What a target of this name declares: the group and the path of each output, then of each output of
/// a failure.
fn declare(def: &mut TargetDef) -> anyhow::Result<()> {
    if def.addr.name == "is_another_target" {
        def.addr = parse_addr("//a:another")?;
    }
    let long = |bytes| "g".repeat(bytes);
    let of = |group: &str, path: &str| (group.to_owned(), path.to_owned());
    let (outputs, failures) = match &*def.addr.name {
        "output_escapes" => (vec![of("", "../a")], vec![]),
        "output_group_is_a_path" => (vec![of("a/b", "a")], vec![]),
        "output_group_is_there_twice" => (vec![of("g", "a"), of("g", "b")], vec![]),
        "failure_escapes" => (vec![], vec![of("", "../a")]),
        "failure_group_is_a_path" => (vec![], vec![of("", "a"), of("a/b", "a")]),
        "failure_group_has_a_zero_byte" => (vec![], vec![of("a\0", "a")]),
        "failure_group_is_too_long" => (vec![], vec![of(&long(129), "a")]),
        "failure_group_is_there_twice" => (vec![], vec![of("", "a"), of("", "b")]),
        "groups_are_fine" => (
            vec![of("g", "a"), of("", "a")],
            vec![of("g", "a"), of("", "a"), of(&long(128), "a")],
        ),
        _ => return Ok(()),
    };
    let outputs = outputs.into_iter().map(|(group, path)| Output {
        group,
        paths: vec![Path {
            content: Content::FilePath(path),
            codegen_tree: CodegenMode::None,
            collect: true,
        }],
    });
    let failures = failures.into_iter().map(|(group, path)| FailureOutput {
        group,
        paths: vec![Content::FilePath(path)],
    });
    def.outputs = outputs.collect();
    def.failure_outputs = failures.collect();
    Ok(())
}

/// What a target of this name runs in, and what those that run in it are keyed on.
fn relate(def: &mut TargetDef) -> anyhow::Result<()> {
    let runner = match &*def.addr.name {
        "runs_in_it" => "//a:environment",
        "runs_in_a_group" => "//a:environments",
        "environment" => {
            def.cache.enabled = true;
            def.cache.dependents_key = DependentsKey::Hashin;
            return Ok(());
        }
        _ => return Ok(()),
    };
    def.inputs.push(Input {
        r#ref: TargetAddr {
            r#ref: parse_addr(runner)?,
            ..Default::default()
        },
        mode: InputMode::Standard,
        origin_id: "runner".to_owned(),
        annotations: Default::default(),
        hashed: true,
        runtime: false,
        origin: InputOrigin::Runner,
        dep_name: String::new(),
    });
    Ok(())
}

/// The text that the target's option `name` has.
fn option<'a>(spec: &'a TargetSpec, name: &str) -> Option<&'a str> {
    match spec.config.get(name)? {
        Value::String(text) => Some(text),
        _ => None,
    }
}

#[async_trait::async_trait]
impl ManagedDriver for Reads {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = "reads".to_owned();
        Ok(ConfigResponse { name })
    }

    fn schema(&self) -> DriverSchema {
        let file = DriverField {
            name: "file".to_owned(),
            ty: ParamType::String,
            doc: "Where it writes what it does.".to_owned(),
            required: false,
            deferred: true,
        };
        DriverSchema {
            fields: vec![file],
            accepts_deferred: false,
        }
    }

    /// The def says what it saw, and where it ran.
    async fn parse(
        &self,
        request: ParseRequest,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = request.target_spec;
        begin(
            &spec.addr.name,
            option(&spec, "file").map(Into::into),
            token,
        )
        .await?;
        let thread = std::thread::current();
        let saw = serde_json::json!({
            "request": request.request_id,
            "thread": thread.name(),
            "declared_at": spec.source.is_some(),
        });
        let mut target_def = TargetDef {
            addr: spec.addr.clone(),
            raw_def: Arc::new(saw),
            // The engine takes no def without one.
            hash: vec![1],
            ..Default::default()
        };
        declare(&mut target_def)?;
        relate(&mut target_def)?;
        Ok(ParseResponse { target_def })
    }

    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let mut target_def = request.target_def;
        let own = serde_json::to_value(&*target_def.raw_def)?;
        begin(&target_def.addr.name, file(&own), token).await?;
        let handed = request.sandbox.parts();
        let mut env: Vec<&String> = handed.env.keys().collect();
        env.sort();
        target_def.raw_def = Arc::new(serde_json::json!({
            "request": request.request_id,
            "thread": std::thread::current().name(),
            "tools": handed.tools,
            "deps": handed.deps,
            "env": env,
            "own": own,
        }));
        declare(&mut target_def)?;
        Ok(ApplyTransitiveResponse { target_def })
    }

    async fn run<'a, 'io>(
        &self,
        request: ManagedRunRequest<'a, 'io>,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = request.request.target;
        let own = serde_json::to_value(def.raw_def)?;
        begin(&def.addr.name, file(&own), token).await?;
        run::run(request, file(&own), token).await
    }

    async fn check_network(
        &self,
        request: NetworkCheckRequest<'_>,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<NetworkCheck> {
        let def = request.target;
        let own = serde_json::to_value(&def.raw_def)?;
        begin(&def.addr.name, file(&own), token).await?;
        Ok(run::check(request, token).await)
    }

    fn streams_log(&self) -> bool {
        false
    }

    fn arms_run_clock(&self) -> bool {
        true
    }

    fn forwards_transitive(&self) -> bool {
        true
    }
}
