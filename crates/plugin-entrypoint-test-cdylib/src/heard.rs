//! More components for `old_hephs.rs` in `crates/bin-e2e`: a provider with a
//! driver whose output is cached, a function and a hook. The plugin has them
//! only with the option `heard: <file>`, so that heph asks them in no other
//! workspace.

use hcore::events::{BuildEvent, BuildEventKind};
use plugin_sdk::addr::{Addr, parse_addr};
use plugin_sdk::driver::targetdef::path::{Content, Path};
use plugin_sdk::driver::targetdef::{CacheConfig, Output, TargetDef};
use plugin_sdk::driver::{
    self, ApplyTransitiveRequest, ApplyTransitiveResponse, DriverSchema, ParseRequest,
    ParseResponse,
};
use plugin_sdk::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use plugin_sdk::hook::Hook;
use plugin_sdk::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse, Provider,
    TargetSpec,
};
use plugin_sdk::value::{FnSignature, ParamType, Value};
use plugin_sdk::{BoxFuture, Cancellable, Plugin, anyhow, async_trait};
use plugin_sdk::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

pub fn add(plugin: Plugin, name: &str, heard: PathBuf) -> Plugin {
    plugin
        .driver(Arc::new(Greet))
        .provider(Arc::new(Given {
            driver: format!("{name}.greet"),
        }))
        .function(PluginFnDef::new(
            "greeting",
            FnSignature::returning(ParamType::String),
            Arc::new(Greeting),
        ))
        .hook(Arc::new(Failures { heard }))
}

const GREETING: &str = "hello";

/// Writes the same file each time. Its output is cached, so a second run is a
/// cache hit.
struct Greet;

#[async_trait]
impl ManagedDriver for Greet {
    fn config(&self, _: driver::ConfigRequest) -> anyhow::Result<driver::ConfigResponse> {
        Ok(driver::ConfigResponse::new("greet"))
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = req.target_spec.addr.clone();
        let file = Path::new(Content::FilePath(format!("{}/greeting", addr.package)));
        let mut def = TargetDef::new(addr);
        def.outputs = vec![Output::new("", vec![file])];
        def.hash = GREETING.into();
        def.cache = CacheConfig::on(false);
        Ok(ParseResponse::new(def))
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse::new(req.target_def))
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        std::fs::create_dir_all(&req.sandbox_pkg_dir)?;
        std::fs::write(req.sandbox_pkg_dir.join("greeting"), GREETING)?;
        Ok(ManagedRunResponse::default())
    }
}

/// Has one target, `//given:greet`, in a package that has no BUILD file.
struct Given {
    driver: String,
}

type Listed<T> = anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<T>> + Send>>;

fn given() -> anyhow::Result<Addr> {
    parse_addr("//given:greet")
}

impl Provider for Given {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse::new(""))
    }

    fn list<'a>(
        &'a self,
        req: ListRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Listed<ListResponse>> {
        Box::pin(async move {
            let addr = given()?;
            let here = (addr.package == req.package).then(|| Ok(ListResponse::addr_only(addr)));
            Ok(Box::new(here.into_iter()) as Box<_>)
        })
    }

    fn list_packages<'a>(
        &'a self,
        _: ListPackagesRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Listed<ListPackageResponse>> {
        Box::pin(async {
            let package = ListPackageResponse::new(given()?.package.clone());
            Ok(Box::new(std::iter::once(Ok(package))) as Box<_>)
        })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            if req.addr != given().map_err(GetError::Other)? {
                return Err(GetError::NotFound);
            }
            Ok(GetResponse::new(TargetSpec::new(
                req.addr,
                self.driver.as_str(),
            )))
        })
    }

    fn probe<'a>(
        &'a self,
        _: ProbeRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async { Ok(ProbeResponse::new(Vec::new())) })
    }
}

struct Greeting;

#[async_trait]
impl PluginFn for Greeting {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(GREETING.to_owned()).into())
    }
}

/// Appends a line to `heard` for each target that failed: its address, the
/// text of its log, and whether heph said which run wrote that log. Protocol
/// number 2 changes the shape of the log and adds which run wrote it.
struct Failures {
    heard: PathBuf,
}

impl Hook for Failures {
    fn name(&self) -> String {
        "failures".to_owned()
    }

    fn on_event(&self, ev: &BuildEvent) {
        let BuildEventKind::ResultEnd {
            addr,
            failure: Some(failure),
            ..
        } = &ev.kind
        else {
            return;
        };
        let log = failure.log.clone().unwrap_or_default();
        let text = match &log.path {
            Some(path) => std::fs::read_to_string(path).unwrap_or_else(|err| err.to_string()),
            None => "no path".to_owned(),
        };
        let run = log.fill_id.map_or("not said", |_| "said");
        let line = format!("{} log={} run={run}\n", addr.format(), text.trim());
        let file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&self.heard);
        if let Err(err) = file.and_then(|mut file| file.write_all(line.as_bytes())) {
            tracing::warn!(error = %err, "writing what the hook heard");
        }
    }

    fn on_close(&self) {}
}
