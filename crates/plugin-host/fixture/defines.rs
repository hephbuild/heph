//! A driver whose defs have something in every field that a driver sets, and a hash over all that heph
//! gives it. The tests ask it in the library, linked in, and over the pipe: those of `plugin-link-pipe`
//! have this file too.

use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hmodel::htaddr::parse_addr;
use hplugin::driver::sandbox::Sandbox;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{
    CacheConfig, DependentsKey, Entrypoint, FailureOutput, Input, InputMode, InputOrigin, Output,
    TargetDef, Workdir,
};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    MaxAgeLocal, ParseRequest, ParseResponse, Resources, TargetAddr, Timeout,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

pub struct Defines {
    /// Its targets are entrypoints, which not every link can carry.
    pub entrypoint: bool,
}

/// The same for the same value, whatever order a map has here.
fn text(value: &Value) -> String {
    match value {
        Value::Map(map) => format!("{:?}", in_order(map, text)),
        Value::List(list) => format!("{:?}", list.iter().map(text).collect::<Vec<_>>()),
        other => format!("{other:?}"),
    }
}

fn in_order<T>(map: &HashMap<String, T>, text: fn(&T) -> String) -> BTreeMap<String, String> {
    map.iter().map(|(k, v)| (k.clone(), text(v))).collect()
}

fn passed_on(transitive: &Sandbox) -> String {
    let (tools, deps) = (&transitive.tools, &transitive.deps);
    let env = in_order(&transitive.env, |env| format!("{env:?}"));
    format!("{tools:?} {deps:?} {env:?}")
}

fn input(origin: InputOrigin, output: Option<&str>, dep_name: &str) -> anyhow::Result<Input> {
    Ok(Input {
        r#ref: TargetAddr {
            r#ref: parse_addr("//a/b:dep@k=v")?,
            output: output.map(str::to_owned),
            filters: vec!["*.go".to_owned()],
        },
        mode: match origin {
            InputOrigin::Tools => InputMode::Tool,
            _ => InputMode::Standard,
        },
        origin_id: format!("{origin:?}|0"),
        annotations: BTreeMap::from([("read_only".to_owned(), "true".to_owned())]),
        hashed: !matches!(origin, InputOrigin::RuntimeDeps),
        runtime: true,
        origin,
        dep_name: dep_name.to_owned(),
    })
}

fn output(group: &str, content: Content, codegen_tree: CodegenMode) -> Output {
    let path = Path {
        content,
        codegen_tree,
        collect: true,
    };
    Output {
        group: group.to_owned(),
        paths: vec![path],
    }
}

#[async_trait::async_trait]
impl ManagedDriver for Defines {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = "defines".to_owned();
        Ok(ConfigResponse { name })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        request: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = &request.target_spec;
        let options = in_order(&spec.config, text);
        let hash = format!(
            "{:?} {} {:?} {options:?} {}",
            spec.addr,
            spec.driver,
            spec.labels,
            passed_on(&spec.transitive)
        );
        let pools = [("memory", "4G"), ("cpu", "0.5"), ("gpu", "1")];
        let pools = pools.map(|(pool, amount)| (pool.to_owned(), amount.to_owned()));
        let file = |path: &str| Content::FilePath(path.to_owned());
        let in_place = CodegenMode::InPlace {
            write_on_failure: true,
        };
        let target_def = TargetDef {
            addr: spec.addr.clone(),
            labels: spec.labels.clone(),
            raw_def: Arc::new(serde_json::json!({"options": options, "a": [1.5, null, "ü"]})),
            inputs: vec![
                input(InputOrigin::Deps, Some(""), "lib")?,
                input(InputOrigin::RuntimeDeps, None, "")?,
                input(InputOrigin::Tools, Some("bin"), "")?,
            ],
            outputs: vec![
                output("", file("a/out"), CodegenMode::None),
                output("d", Content::DirPath("a/dir".to_owned()), CodegenMode::Copy),
                output("g", Content::Glob("a/**/*.go".to_owned()), in_place),
            ],
            failure_outputs: vec![FailureOutput {
                group: "logs".to_owned(),
                paths: vec![Content::Glob("a/*.log".to_owned())],
            }],
            support_files: output("", file("a/support"), CodegenMode::None).paths,
            cache: CacheConfig {
                enabled: true,
                remote_enabled: true,
                history: 3,
                max_age_local: Some(MaxAgeLocal::new(Duration::from_secs(60))?),
                dependents_key: DependentsKey::Hashin,
            },
            entrypoint: self
                .entrypoint
                .then(|| Entrypoint::new(true, Workdir::TreePackage).with_pty()),
            hash: hash.into_bytes(),
            transparent: true,
            resources: Resources::try_from_pairs(pools)?,
            timeout: Some(Timeout::new(Duration::from_millis(1500))?),
            strict_references: true,
            ..Default::default()
        };
        Ok(ParseResponse { target_def })
    }

    /// The driver's own part of the def comes back to it, and is in the hash once more.
    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let mut target_def = request.target_def;
        let own = serde_json::to_string(&*target_def.raw_def)?;
        let inputs = serde_json::to_string(&target_def.inputs)?;
        let more = format!(" {own} {inputs} {}", passed_on(&request.sandbox));
        target_def.hash.extend(more.into_bytes());
        Ok(ApplyTransitiveResponse { target_def })
    }

    async fn run<'a, 'io>(
        &self,
        _: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        anyhow::bail!("nothing runs its targets")
    }
}
