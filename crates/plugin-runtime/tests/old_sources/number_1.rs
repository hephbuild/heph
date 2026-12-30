//! What an author wrote when heph spoke protocol number 1, and has not touched since. It is never
//! edited: if a change in heph means editing it, it is that change that is wrong. Once number 1 is
//! merged, `scripts/protocol-frozen.sh` refuses an edit.

use plugin_sdk::driver::targetdef::path::{CodegenMode, Content, Path};
use plugin_sdk::driver::targetdef::{
    CacheConfig, DependentsKey, Entrypoint, FailureOutput, Input, InputMode, InputOrigin, Output,
    READ_ONLY_ANNOTATION, TargetDef, Workdir,
};
use plugin_sdk::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverField,
    DriverSchema, MaxAgeLocal, ParseRequest, ParseResponse, Resources, TargetAddr, Timeout,
};
use plugin_sdk::value::{ParamType, Value};
use plugin_sdk::{Cancellable, anyhow, async_trait};
use plugin_sdk::{CreateCx, Plugin};
use plugin_sdk::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use std::sync::Arc;
use std::time::Duration;

pub fn build(_: CreateCx) -> anyhow::Result<Plugin> {
    Ok(Plugin::new().driver(Arc::new(Copies)))
}

/// Copies `src`. A target's name says how much its def has.
struct Copies;

#[async_trait]
impl ManagedDriver for Copies {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse::new("copies"))
    }

    fn schema(&self) -> DriverSchema {
        let src = DriverField::new("src", ParamType::String, "What it copies.", true);
        DriverSchema::default().with_fields(vec![src])
    }

    async fn parse(
        &self,
        request: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = &request.target_spec;
        let Some(Value::String(src)) = spec.config.get("src") else {
            anyhow::bail!("`src` is not a text");
        };
        let pkg = &spec.addr.package;
        let file = |name: &str| Content::FilePath(format!("{pkg}/{name}"));
        let def = TargetDef::new(spec.addr.clone())
            .with_labels(spec.labels.clone())
            .with_hash(format!("copies 1 {src}"));
        let def = match spec.addr.name.as_str() {
            "plain" => def.with_outputs(vec![Output::new("", vec![Path::new(file("copy"))])]),
            "tool" => def
                .with_entrypoint(Some(Entrypoint::new(true, Workdir::Caller).with_pty()))
                .with_strict_references(true),
            _ => {
                let dep = TargetAddr::parse(src, pkg)?;
                let read_only = [(READ_ONLY_ANNOTATION.to_owned(), "true".to_owned())];
                let input = |mode, id: &str| {
                    Input::standard(dep.clone(), mode, id.to_owned(), read_only.clone().into())
                };
                let copy = Path::new(file("copy")).with_collect(true);
                let tree = Path::new(Content::DirPath(format!("{pkg}/tree")))
                    .with_codegen_tree(CodegenMode::Copy);
                let cache = CacheConfig::on(true)
                    .with_history(3)
                    .with_max_age_local(Some(MaxAgeLocal::new(Duration::from_secs(60))?))
                    .with_dependents_key(DependentsKey::Hashin);
                def.with_def(src.clone())
                    .with_inputs(vec![
                        input(InputMode::Standard, "dep|src|0")
                            .with_origin(InputOrigin::Deps)
                            .with_dep_name("src"),
                        input(InputMode::Tool, "tool|0").with_runtime(false),
                        input(InputMode::Standard, "dep|run|0").with_hashed(false),
                    ])
                    .with_outputs(vec![Output::new("", vec![copy, tree])])
                    .with_failure_outputs(vec![FailureOutput::new("why", vec![file("why.txt")])])
                    .with_support_files(vec![Path::new(Content::Glob(format!("{pkg}/*.log")))])
                    .with_cache(cache)
                    .with_pty(true)
                    .with_transparent(true)
                    .with_resources(Resources::from_config(&spec.config)?)
                    .with_timeout(Some(Timeout::new(Duration::from_secs(90))?))
            }
        };
        Ok(ParseResponse::new(def))
    }

    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        // As every def was made before the setters: field by field.
        let mut def = request.target_def;
        def.labels.push("transitive".to_owned());
        def.hash = "copies 1 transitive".into();
        Ok(ApplyTransitiveResponse::new(def))
    }

    async fn run<'a, 'io>(
        &self,
        request: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        std::fs::write(request.sandbox_pkg_dir.join("copy"), "")?;
        Ok(ManagedRunResponse::default())
    }
}
