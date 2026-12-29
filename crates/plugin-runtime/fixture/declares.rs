//! Components that do something as they say what they are: one of each kind that panics, and a hook
//! that logs. A provider, a driver and a source start all the same, and do a little.
#![expect(
    clippy::unreachable,
    reason = "a plugin that does not start is asked for nothing"
)]

use futures::future::BoxFuture;
use hcore::events::BuildEvent;
use hcore::hasync::Cancellable;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hexecrunner::SpecRewrite;
use hexecrunner::registry::{ExecRunner, RunnerCtx};
use hplugin::cache_backend::{
    BackendContext, BackendDecl, CacheBackendFactory, OpenRequest, Opened,
};
use hplugin::credential::source::{
    Acquired, CredentialSource, MaterialKindDecl, ProbeOutcome, SignIn, SourceContext, Yield,
};
use hplugin::credential::{CredentialPresenter, Material, PresentRequest, PresenterDecl, Rendered};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, DriverField, DriverSchema, HostPath,
    ParseRequest, ParseResponse,
};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::hook::Hook;
use hplugin::provider::{
    GetError, GetRequest, GetResponse, ListPackageResponse, ListPackagesRequest, ListRequest,
    ListResponse, ProbeRequest, ProbeResponse, Provider, StateField, StateSchema,
};
use hplugin::{driver, provider};
use plugin_sdk::Plugin;
use plugin_sdk::host::{Adapter, AdapterInfo, Components, Guest, RequiresError};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The plugin with one component of the kind in its name, if it is one of these: `driver_panics_in_schema`,
/// or `driver_missays_schema` for one that no message can hold.
pub(super) fn plugin(name: &str) -> Option<Plugin> {
    if name.starts_with("meets_") {
        return Some(Plugin::new().hook(Arc::new(Meets(name.to_owned()))));
    }
    if name == "opts_into_nothing" {
        return Some(opts_into_nothing());
    }
    let panics = name.split_once("_panics_in_");
    let (says, at) = panics.or_else(|| name.split_once("_missays_"))?;
    let it = Arc::new(Panics {
        at: at.to_owned(),
        missays: panics.is_none(),
    });
    let plugin = Plugin::new();
    Some(match says {
        "provider" => plugin.provider(it),
        "driver" => plugin.driver(it),
        "hook" => plugin.hook(it),
        "runner" => plugin.runner(it),
        "presenter" => plugin.presenter(it),
        "source" => plugin.source(it),
        "backend" => plugin.cache_backend(it),
        "host" => plugin.adapter(it),
        _ => return None,
    })
}

/// One component of each kind, whose author has written what its trait demands and no more.
fn opts_into_nothing() -> Plugin {
    let it = Arc::new(Panics {
        at: String::new(),
        missays: false,
    });
    Plugin::new()
        .provider(it.clone())
        .driver(it.clone())
        .function(PluginFnDef {
            name: "it".to_owned(),
            signature: FnSignature {
                positional: Vec::new(),
                named: Vec::new(),
                variadic: None,
                returns: ParamType::String,
            },
            doc: String::new(),
            func: it.clone(),
        })
        .hook(it.clone())
        .runner(it.clone())
        .presenter(it.clone())
        .source(it.clone())
        .cache_backend(it)
        .adapter(Arc::new(super::hosts::Here))
}

/// Logs the plugin's name as it says its own, once another one of its kind is there too: then both
/// plugins are open.
struct Meets(String);

impl Hook for Meets {
    fn name(&self) -> String {
        static THERE: AtomicUsize = AtomicUsize::new(0);
        THERE.fetch_add(1, Ordering::SeqCst);
        let start = Instant::now();
        while THERE.load(Ordering::SeqCst) < 2 {
            assert!(start.elapsed() < Duration::from_secs(60), "nobody else");
            std::thread::sleep(Duration::from_millis(1));
        }
        tracing::info!("a hook of {}", self.0);
        "meets".to_owned()
    }

    fn on_event(&self, _: &BuildEvent) {
        unreachable!()
    }

    fn on_close(&self) {}
}

/// Panics as it is asked for one thing.
struct Panics {
    /// The method, or `declaration` for each but `name` and `drop`.
    at: String,
    /// It does not panic there, and answers with what can't be sent.
    missays: bool,
}

impl Panics {
    fn asked(&self, what: &str) {
        let all = self.at == "declaration" && !["name", "drop"].contains(&what);
        if !self.missays && (all || self.at == what) {
            panic!("a panic in its {what}");
        }
    }

    fn name(&self) -> &'static str {
        self.asked("name");
        "it"
    }

    /// The type of its only option.
    fn takes(&self) -> ParamType {
        match self.missays {
            true => ParamType::Union(Vec::new()),
            false => ParamType::String,
        }
    }
}

impl Drop for Panics {
    fn drop(&mut self) {
        self.asked("drop");
    }
}

impl Adapter for Panics {
    fn info(&self) -> AdapterInfo {
        self.asked("info");
        AdapterInfo::new("it", &[], "nothing")
    }

    fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
        unreachable!()
    }

    fn start(&self, _: Guest) -> anyhow::Result<Components> {
        unreachable!()
    }
}

impl Provider for Panics {
    fn config(&self, _: provider::ConfigRequest) -> anyhow::Result<provider::ConfigResponse> {
        let name = self.name().to_owned();
        Ok(provider::ConfigResponse { name })
    }

    fn state_schema(&self) -> Option<StateSchema> {
        self.asked("state_schema");
        let field = StateField {
            name: "own".to_owned(),
            ty: self.takes(),
            doc: String::new(),
            required: false,
        };
        let fields = vec![field];
        Some(StateSchema { fields })
    }

    fn address_args(&self) -> Vec<String> {
        self.asked("address_args");
        vec!["v".to_owned()]
    }

    fn get<'a>(
        &'a self,
        _: GetRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async { Err(GetError::NotFound) })
    }

    fn probe<'a>(
        &'a self,
        _: ProbeRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        unreachable!()
    }

    fn list<'a>(
        &'a self,
        _: ListRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        unreachable!()
    }

    fn list_packages<'a>(
        &'a self,
        _: ListPackagesRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        unreachable!()
    }
}

#[async_trait::async_trait]
impl ManagedDriver for Panics {
    fn config(&self, _: driver::ConfigRequest) -> anyhow::Result<driver::ConfigResponse> {
        let name = self.name().to_owned();
        Ok(driver::ConfigResponse { name })
    }

    fn schema(&self) -> DriverSchema {
        self.asked("schema");
        let field = DriverField {
            name: "own".to_owned(),
            ty: self.takes(),
            doc: String::new(),
            required: false,
            deferred: false,
        };
        DriverSchema {
            fields: vec![field],
            accepts_deferred: false,
        }
    }

    fn streams_log(&self) -> bool {
        self.asked("streams_log");
        false
    }

    fn arms_run_clock(&self) -> bool {
        self.asked("arms_run_clock");
        true
    }

    fn forwards_transitive(&self) -> bool {
        self.asked("forwards_transitive");
        true
    }

    async fn parse(
        &self,
        _: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        unreachable!()
    }

    async fn apply_transitive(
        &self,
        _: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        unreachable!()
    }

    async fn run<'a, 'io>(
        &self,
        _: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        Ok(ManagedRunResponse {
            artifacts: Vec::new(),
            host_paths: vec![HostPath::new("/it/ran")?],
        })
    }
}

impl Hook for Panics {
    fn name(&self) -> String {
        self.name().to_owned()
    }

    fn on_event(&self, _: &BuildEvent) {
        unreachable!()
    }

    fn on_close(&self) {
        unreachable!()
    }
}

#[async_trait::async_trait]
impl ExecRunner for Panics {
    fn name(&self) -> &str {
        self.name()
    }

    fn supplies_environment(&self) -> bool {
        self.asked("declaration");
        false
    }

    async fn prepare(&self, _: &RunnerCtx<'_>, _: SpecRewrite) -> anyhow::Result<SpecRewrite> {
        unreachable!()
    }
}

#[async_trait::async_trait]
impl CredentialSource for Panics {
    fn name(&self) -> &str {
        self.name()
    }

    /// All that a source says of itself.
    fn sign_in(&self) -> Option<&dyn SignIn> {
        self.asked("sign_in");
        None
    }

    async fn yields(&self, _: &serde_json::Value, _: &[MaterialKindDecl]) -> anyhow::Result<Yield> {
        unreachable!()
    }

    async fn probe(
        &self,
        _: &dyn SourceContext,
        _: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        unreachable!()
    }

    async fn acquire(
        &self,
        _: &dyn SourceContext,
        _: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        Ok(Acquired::Material(Material {
            fields: [("token".to_owned(), "t".to_owned())].into(),
            ..Material::default()
        }))
    }
}

#[async_trait::async_trait]
impl CredentialPresenter for Panics {
    fn name(&self) -> &str {
        self.name()
    }

    fn declaration(&self) -> PresenterDecl {
        self.asked("declaration");
        PresenterDecl::default()
    }

    async fn present(&self, _: &PresentRequest) -> anyhow::Result<Rendered> {
        unreachable!()
    }
}

#[async_trait::async_trait]
impl CacheBackendFactory for Panics {
    fn name(&self) -> &str {
        self.name()
    }

    fn declaration(&self) -> BackendDecl {
        self.asked("declaration");
        BackendDecl::default()
    }

    async fn open(&self, _: Arc<dyn BackendContext>, _: OpenRequest) -> anyhow::Result<Opened> {
        unreachable!()
    }
}

#[async_trait::async_trait]
impl PluginFn for Panics {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        unreachable!()
    }
}
