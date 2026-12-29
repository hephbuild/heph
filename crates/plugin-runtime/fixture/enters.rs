//! A driver of entrypoints. `tests/library/entered.rs` also has it without a library, and compares what
//! the same run is given either way: nothing here may need the plugin around it.

use anyhow::Context as _;
use hcore::hartifactcontent::WalkEntryKind;
use hcore::hasync::Cancellable;
use hcore::process::CallerState as _;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hmodel::htpkg::PkgBuf;
use hplugin::driver::targetdef::{
    CacheConfig, Entrypoint, FailureOutput, Input, InputMode, InputOrigin, TargetDef, Workdir, path,
};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    DriverSchema, ParseRequest, ParseResponse, RunStdio, SourceMap, TargetAddr,
};
use hplugin::error::{Exit, ProcessFailed};
use hplugin::htspec::Spec;
use std::ffi::OsStr;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

#[derive(Spec)]
struct Options {
    /// Takes references.
    says: Deferred<String>,
    /// The one target that it needs.
    needs: String,
    /// Where each run writes what it was given.
    file: String,
}

pub(super) struct Enters;

#[async_trait::async_trait]
impl ManagedDriver for Enters {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = "enters".to_owned();
        Ok(ConfigResponse { name })
    }

    fn schema(&self) -> DriverSchema {
        Options::schema()
    }

    async fn parse(
        &self,
        request: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = request.target_spec;
        let Options { says, needs, file } = Options::from(&spec.config)?;
        let own = serde_json::to_value((says, file))?;
        // The one that fails has a report in its sandbox.
        let workdir = match &*spec.addr.name {
            "fails" => Workdir::Sandbox,
            _ => Workdir::Caller,
        };
        let target_def = TargetDef {
            addr: spec.addr.clone(),
            hash: serde_json::to_vec(&own)?,
            raw_def: Arc::new(own),
            entrypoint: Some(Entrypoint::new(true, workdir)),
            inputs: vec![Input {
                r#ref: TargetAddr::parse(&needs, &PkgBuf::from(""))?,
                mode: InputMode::Standard,
                origin_id: "dep".to_owned(),
                annotations: Default::default(),
                hashed: true,
                runtime: true,
                origin: InputOrigin::Deps,
                dep_name: String::new(),
            }],
            failure_outputs: vec![FailureOutput {
                group: String::new(),
                paths: vec![path::Content::FilePath("a/report".to_owned())],
            }],
            cache: CacheConfig::off(),
            ..Default::default()
        };
        Ok(ParseResponse { target_def })
    }

    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let target_def = request.target_def;
        Ok(ApplyTransitiveResponse { target_def })
    }

    async fn run<'a, 'io>(
        &self,
        request: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let own = serde_json::to_value(request.request.target.raw_def)?;
        let (says, file): (Deferred<String>, String) = serde_json::from_value(own)?;
        std::fs::write(file, serde_json::to_vec(&given(&request, &says)?)?)?;
        if request.request.target.addr.name == "fails" {
            std::fs::create_dir_all(&request.sandbox_pkg_dir)?;
            std::fs::write(request.sandbox_pkg_dir.join("report"), "a report")?;
            return Err(ProcessFailed::new("exit status: 3", Some(Exit::Code(3))).into());
        }
        Ok(ManagedRunResponse {
            artifacts: Vec::new(),
            host_paths: Vec::new(),
        })
    }
}

/// All that a run is given, without what no two runs have in common: its own directory, and its ids, of
/// which this says whether they are there.
fn given(
    managed: &ManagedRunRequest<'_, '_>,
    says: &Deferred<String>,
) -> anyhow::Result<serde_json::Value> {
    let request = &managed.request;
    let below = |dir: &Path| {
        let below = dir.strip_prefix(&managed.sandbox_dir);
        below.map(|below| below.display().to_string())
    };
    let text = |text: &OsStr| text.to_string_lossy().into_owned();
    let mut inputs = Vec::new();
    for input in &managed.inputs {
        let mut files = Vec::new();
        for entry in input.input.artifact.content.walk()? {
            let entry = entry?;
            if let WalkEntryKind::File { mut data, .. } = entry.kind {
                let mut text = String::new();
                data.read_to_string(&mut text)?;
                files.push((entry.path.display().to_string(), text));
            }
        }
        let from = input.input.source_addr.format();
        inputs.push((&input.input.origin_id, from, files));
    }
    let options = &request.options;
    let env = options.base_env.as_ref();
    let env =
        env.map(|env| Vec::from_iter(env.iter().map(|(key, value)| (text(key), text(value)))));
    let args = options.args.as_ref();
    let args = args.map(|args| Vec::from_iter(args.iter().map(|arg| text(arg))));
    let RunStdio::Inherit(caller) = &options.stdio else {
        anyhow::bail!("not in the caller's place: {:?}", options.stdio);
    };
    let caller = (caller.dispositions(), caller.nofile(), caller.blocked());
    Ok(serde_json::json!({
        "hashin": request.hashin,
        "ids": [request.request_id.is_empty(), request.run_id.is_empty()],
        "root": request.tree_root_path,
        "dirs": [below(&managed.sandbox_ws_dir)?, below(&managed.sandbox_pkg_dir)?],
        "inputs": inputs,
        "says": request.resolve(says).context("what it says")?,
        "cwd": options.cwd,
        "env": env,
        "args": args,
        "caller": format!("{caller:?}"),
        "allotment": format!("{:?}", request.allotment),
        "streams": [request.stdin.is_some(), request.stdout.is_some(), request.stderr.is_some()],
        "log_capture": request.log_capture,
        "source_map": matches!(request.source_map, SourceMap::Sent(Some(_))),
        "mounts": [request.scratch.len(), request.credentials.len()],
    }))
}
