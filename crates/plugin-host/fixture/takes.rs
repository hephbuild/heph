//! A driver whose options are made by `#[derive(Spec)]`, as an author's are: some take a reference such
//! as `${read://a:b}`, and one does not. An output is what the options come to at the run.

use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::outputartifact::{Content, ContentRaw, OutputArtifact, Type};
use hplugin::driver::targetdef::{CacheConfig, Output, TargetDef, path};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    DriverSchema, ParseRequest, ParseResponse,
};
use hplugin::htspec::Spec;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Spec)]
struct Options {
    /// Takes no reference.
    plain: String,
    /// Takes one.
    role: Deferred<String>,
    /// Each takes one.
    vars: BTreeMap<String, Deferred<String>>,
}

/// What its def keeps: the [`Options`], in their order.
type Own = (String, Deferred<String>, BTreeMap<String, Deferred<String>>);

pub(super) struct Takes;

#[async_trait::async_trait]
impl ManagedDriver for Takes {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = "takes".to_owned();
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
        let Options { plain, role, vars } = Options::from(&spec.config)?;
        let own: Own = (plain, role, vars);
        let own = serde_json::to_value(own)?;
        let target_def = TargetDef {
            addr: spec.addr.clone(),
            hash: serde_json::to_vec(&own)?,
            raw_def: Arc::new(own),
            outputs: vec![Output {
                group: String::new(),
                paths: vec![path::Path {
                    content: path::Content::FilePath("a/taken".to_owned()),
                    codegen_tree: Default::default(),
                    collect: false,
                }],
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
        let request = request.request;
        let own = serde_json::to_value(request.target.raw_def)?;
        let (plain, role, vars): Own = serde_json::from_value(own)?;
        let mut text = format!("{plain} {}", request.resolve(&role)?);
        for (name, value) in &vars {
            text.push_str(&format!(" {name}={}", request.resolve(value)?));
        }
        let made = OutputArtifact {
            group: String::new(),
            name: "taken".to_owned(),
            r#type: Type::Output,
            content: Content::Raw(ContentRaw {
                data: text.into_bytes(),
                path: "a/taken".to_owned(),
                x: false,
            }),
            hashout: String::new(),
        };
        Ok(ManagedRunResponse {
            artifacts: vec![made],
            host_paths: Vec::new(),
        })
    }
}
