//! The smallest plugin that has a driver, a provider and a function.

use plugin_sdk::addr::{ListedFacts, parse_addr};
use plugin_sdk::driver::targetdef::path::{Content, Path};
use plugin_sdk::driver::targetdef::{Output, TargetDef};
use plugin_sdk::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse, Resources,
};
use plugin_sdk::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use plugin_sdk::provider::{self, GetError, GetResponse, ListResponse, Provider, TargetSpec};
use plugin_sdk::value::{FnSignature, ParamType, Value};
use plugin_sdk::{BoxFuture, Cancellable, anyhow, async_trait};
use plugin_sdk::{CreateCx, Plugin, PluginDef};
use plugin_sdk::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use std::sync::Arc;

// Shown in docs/PLUGINS.md from here:
plugin_sdk::export!(PluginDef::new(build));

pub fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let driver = format!("{}.greet", cx.name);
    Ok(Plugin::new()
        .driver(Arc::new(Greet))
        .provider(Arc::new(Hello { driver }))
        .function(PluginFnDef::new(
            "greeting",
            FnSignature::returning(ParamType::String),
            Arc::new(Greeting),
        )))
}

const GREETING: &str = "hello\n";

struct Greeting;

#[async_trait]
impl PluginFn for Greeting {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(GREETING.to_owned()).into())
    }
}

/// Writes the greeting to the file `greeting` of the target's package.
struct Greet;

#[async_trait]
impl ManagedDriver for Greet {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse::new("greet"))
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        request: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = request.target_spec.addr.clone();
        let file = Path::new(Content::FilePath(format!("{}/greeting", addr.package)));
        let mut def = TargetDef::new(addr);
        // The output group with no name.
        def.outputs = vec![Output::new("", vec![file])];
        def.hash = GREETING.into();
        // What the target's `resources` declares. It is in no hash.
        def.resources = Resources::from_config(&request.target_spec.config)?;
        Ok(ParseResponse::new(def))
    }

    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse::new(request.target_def))
    }

    async fn run<'a, 'io>(
        &self,
        request: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        std::fs::create_dir_all(&request.sandbox_pkg_dir)?;
        std::fs::write(request.sandbox_pkg_dir.join("greeting"), GREETING)?;
        Ok(ManagedRunResponse::default())
    }
}
// To here.

pub mod grows;

/// Has one target, `//smallest:hello`.
struct Hello {
    driver: String,
}

const TARGET: &str = "//smallest:hello";

type Items<T> = Box<dyn Iterator<Item = anyhow::Result<T>> + Send>;

impl Provider for Hello {
    fn config(&self, _: provider::ConfigRequest) -> anyhow::Result<provider::ConfigResponse> {
        // The plugin's own.
        Ok(provider::ConfigResponse::new(""))
    }

    fn list_packages<'a>(
        &'a self,
        _: provider::ListPackagesRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Items<provider::ListPackageResponse>>> {
        Box::pin(async {
            let pkg = "smallest".into();
            let all = std::iter::once(Ok(provider::ListPackageResponse::new(pkg)));
            Ok(Box::new(all) as Items<_>)
        })
    }

    fn list<'a>(
        &'a self,
        request: provider::ListRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Items<ListResponse>>> {
        Box::pin(async move {
            let addr = parse_addr(TARGET)?;
            let here = addr.package == request.package;
            let hello = ListResponse::with_facts(addr, ListedFacts::default());
            Ok(Box::new(here.then_some(Ok(hello)).into_iter()) as Items<_>)
        })
    }

    fn get<'a>(
        &'a self,
        request: provider::GetRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            if request.addr.format() != TARGET {
                return Err(GetError::NotFound);
            }
            let driver = self.driver.as_str();
            Ok(GetResponse::new(TargetSpec::new(request.addr, driver)))
        })
    }

    fn probe<'a>(
        &'a self,
        _: provider::ProbeRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<provider::ProbeResponse>> {
        Box::pin(async { Ok(provider::ProbeResponse::new(Vec::new())) })
    }
}
