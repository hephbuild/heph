//! A plugin's driver, as heph's own [`ManagedDriver`].

use crate::call::Caller;
use crate::load::Created;
use anyhow::{Context as _, bail};
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hmodel::htaddr::Addr;
use hplugin::diagnostic::Stage;
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse,
};
use plugin_abi::convert1::def::{target_def_from_pb, target_def_to_pb};
use plugin_abi::convert1::spec::{sandbox_to_pb, target_spec_to_pb_without_source};
use plugin_abi::convert1::value::driver_schema_from_pb;
use plugin_abi::protocol::ops::driver;
use plugin_abi::protocol::pb;

pub(crate) fn remote(
    created: Created,
    decl: pb::DriverDecl,
) -> anyhow::Result<Box<dyn ManagedDriver>> {
    let Created {
        name,
        remote,
        caller,
    } = created;
    let handle = driver::Handle::new(remote);
    let schema = schema_of(&name, decl.schema.into_option())?;
    Ok(Box::new(RemoteDriver {
        handle,
        caller,
        name,
        schema,
        streams_log: decl.streams_log.unwrap_or(false),
        arms_run_clock: decl.arms_run_clock.unwrap_or(false),
        forwards_transitive: decl.forwards_transitive.unwrap_or(false),
    }))
}

/// The schema that the driver `name` declares.
pub(crate) fn schema_of(name: &str, declared: Option<pb::Schema>) -> anyhow::Result<DriverSchema> {
    let schema = declared.context("DriverDecl.schema");
    let schema = schema.and_then(driver_schema_from_pb);
    schema.with_context(|| format!("the schema of the driver `{name}`"))
}

struct RemoteDriver {
    // Before `caller`, whose drop can close the connection.
    handle: driver::Handle,
    caller: Caller,
    name: String,
    schema: DriverSchema,
    streams_log: bool,
    arms_run_clock: bool,
    forwards_transitive: bool,
}

impl RemoteDriver {
    /// The def of `asked` that the plugin answered `op` with. An error says who sent it, since nothing
    /// but the plugin can be at fault.
    fn def(
        &self,
        op: &str,
        asked: &Addr,
        answered: Option<pb::TargetDef>,
    ) -> anyhow::Result<TargetDef> {
        let def = answered.context("TargetDef is missing");
        let def = def.and_then(target_def_from_pb).and_then(|def| {
            // It would be run, stored and looked up as another target.
            if def.addr != *asked {
                bail!("TargetDef.addr is {}, and heph asked for {asked}", def.addr);
            }
            Ok(def)
        });
        def.with_context(|| {
            let (plugin, name) = (&self.caller.plugin, &self.name);
            format!(
                "plugin `{plugin}`: driver `{name}` answered `{op}` with what heph does not take"
            )
        })
    }
}

#[async_trait]
impl ManagedDriver for RemoteDriver {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = self.name.clone();
        Ok(ConfigResponse { name })
    }

    fn schema(&self) -> DriverSchema {
        self.schema.clone()
    }

    fn streams_log(&self) -> bool {
        self.streams_log
    }

    /// Its runs send the clock's events then (`run.rs`). One that never starts it is never timed out.
    fn arms_run_clock(&self) -> bool {
        self.arms_run_clock
    }

    fn forwards_transitive(&self) -> bool {
        self.forwards_transitive
    }

    /// The plugin gets no `source`: where a target was declared may not get into its def.
    async fn parse(
        &self,
        request: ParseRequest,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = request.target_spec;
        let pending = self.handle.parse(pb::ParseRequest {
            request_id: Some(request.request_id),
            target_spec: target_spec_to_pb_without_source(&spec)?.into(),
            ..Default::default()
        });
        let about = Some(&spec.addr);
        let answered = self.caller.answered(pending, token, Stage::Parse, about);
        let answer = answered.await?.target_def.into_option();
        let target_def = self.def("parse", &spec.addr, answer)?;
        Ok(ParseResponse { target_def })
    }

    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let def = request.target_def;
        let pending = self.handle.apply_transitive(pb::ApplyTransitiveRequest {
            request_id: Some(request.request_id),
            target_def: target_def_to_pb(&def)?.into(),
            transitive: sandbox_to_pb(&request.sandbox)?.into(),
            ..Default::default()
        });
        let about = Some(&def.addr);
        let answered = self.caller.answered(pending, token, Stage::Link, about);
        let answer = answered.await?.target_def.into_option();
        let target_def = self.def("apply_transitive", &def.addr, answer)?;
        Ok(ApplyTransitiveResponse { target_def })
    }

    async fn run<'a, 'io>(
        &self,
        request: ManagedRunRequest<'a, 'io>,
        token: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        crate::run::run(&self.handle, &self.caller, &self.name, request, token).await
    }
}
