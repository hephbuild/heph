//! A plugin whose one driver, `enters`, makes entrypoints, for `limited_plugin_cli.rs`, which loads it
//! as a real library. Cargo builds it as an example.

use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::{Entrypoint, TargetDef, Workdir};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse,
};
use plugin_sdk::{Plugin, PluginDef};
use std::sync::Arc;

// It wants an option, so that it only loads where somebody hands it what the workspace has.
plugin_sdk::export!(PluginDef::new(|cx| {
    anyhow::ensure!(
        cx.options.contains_key("door"),
        "the option `door` is not set"
    );
    Ok(Plugin::new().driver(Arc::new(Enters)))
}));

struct Enters;

#[async_trait::async_trait]
impl ManagedDriver for Enters {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = "enters".to_owned();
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
        let target_def = TargetDef {
            addr: request.target_spec.addr.clone(),
            entrypoint: Some(Entrypoint::new(false, Workdir::Caller)),
            hash: b"enters".to_vec(),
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
        _: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        Ok(ManagedRunResponse::default())
    }
}
