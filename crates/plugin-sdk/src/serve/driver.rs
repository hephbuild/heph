//! A driver, as heph asks it.

use super::call::{self, Stop};
use super::components::Components;
use super::drops::Held;
use super::runtime::Component;
use anyhow::Context as _;
use hdriver_support::driver_managed::ManagedDriver;
use hplugin::driver::{ApplyTransitiveRequest, ConfigRequest, ParseRequest};
use plugin_abi::convert1::def::{target_def_from_heph, target_def_to_pb};
use plugin_abi::convert1::run::run_from_pb;
use plugin_abi::convert1::spec::{sandbox_from_pb, target_spec_from_pb_without_source};
use plugin_abi::convert1::value::driver_schema_to_pb;
use plugin_abi::protocol::ops::{driver, run};
use plugin_abi::protocol::pb;
use plugin_abi::session::{Cx, Refs};
use std::sync::Arc;

pub(super) fn name(driver: &dyn ManagedDriver) -> anyhow::Result<String> {
    let config = driver.config(ConfigRequest::new());
    Ok(config.context("a driver's `config`, for its name")?.name)
}

pub(super) fn serve(driver: Arc<dyn ManagedDriver>, to: &mut Components<'_>) -> anyhow::Result<()> {
    let (name, of) = to.named("driver", || name(&*driver))?;
    let decl = decl(&*driver, &of);
    let served = Served {
        driver: Held::new(&of, "drop", driver),
        arms_run_clock: decl.arms_run_clock.unwrap_or(false),
        of,
    };
    let entry = driver::Entry::new(name, served);
    to.add(decl, &driver::ABILITIES, entry.serve(to.features()))
}

/// What it says of itself in `create`'s reply. Where that fails, its schema is empty, and the rest as of
/// a driver that says nothing.
fn decl(driver: &dyn ManagedDriver, of: &Component) -> pb::DriverDecl {
    let schema = of.says("schema", || driver.schema());
    let schema = schema.map(|schema| driver_schema_to_pb(&schema));
    let schema = schema.and_then(|schema| of.sends("schema", schema));
    let streams = of.says("streams_log", || driver.streams_log());
    let arms = of.says("arms_run_clock", || driver.arms_run_clock());
    let forwards = of.says("forwards_transitive", || driver.forwards_transitive());
    pb::DriverDecl {
        schema: schema.unwrap_or_default().into(),
        streams_log: streams.unwrap_or(true).then_some(true),
        arms_run_clock: arms.unwrap_or(false).then_some(true),
        forwards_transitive: forwards.unwrap_or(false).then_some(true),
        ..Default::default()
    }
}

/// A driver, served.
struct Served {
    driver: Held<Arc<dyn ManagedDriver>>,
    /// As heph was told, which times a run by it.
    arms_run_clock: bool,
    of: Component,
}

// As a provider's: each method hands its work over before it first waits.
impl driver::Driver for Served {
    type Abilities = ();

    async fn parse(&self, request: pb::ParseRequest, cx: Cx) -> anyhow::Result<pb::ParseReply> {
        let spec = request.target_spec.into_option();
        let spec = target_spec_from_pb_without_source(spec.context("ParseRequest.target_spec")?);
        let spec = spec.context("ParseRequest.target_spec")?;
        let driver = self.driver.clone();
        let key = spec.addr.clone();
        let body = |stop: Stop| async move {
            let id = request.request_id.unwrap_or_default();
            let request = ParseRequest::new(id, Arc::new(spec));
            let parsed = driver.parse(request, &stop).await?;
            Ok(pb::ParseReply {
                target_def: target_def_to_pb(&parsed.target_def)?.into(),
                ..Default::default()
            })
        };
        call::spawn(&self.of, "parse", key, cx, body).await
    }

    async fn apply_transitive(
        &self,
        request: pb::ApplyTransitiveRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::ApplyTransitiveReply> {
        let def = request.target_def.into_option();
        let def = target_def_from_heph(def.context("ApplyTransitiveRequest.target_def")?);
        let def = def.context("ApplyTransitiveRequest.target_def")?;
        // An absent one would add nothing, and read as success.
        let sandbox = request.transitive.into_option();
        let sandbox = sandbox_from_pb(sandbox.context("ApplyTransitiveRequest.transitive")?);
        let sandbox = sandbox.context("ApplyTransitiveRequest.transitive")?;
        let driver = self.driver.clone();
        let key = def.addr.clone();
        let body = |stop: Stop| async move {
            let id = request.request_id.unwrap_or_default();
            let request = ApplyTransitiveRequest::new(id, def, sandbox);
            let applied = driver.apply_transitive(request, &stop).await?;
            Ok(pb::ApplyTransitiveReply {
                target_def: target_def_to_pb(&applied.target_def)?.into(),
                ..Default::default()
            })
        };
        call::spawn(&self.of, "apply_transitive", key, cx, body).await
    }

    async fn run(
        &self,
        request: pb::RunRequest,
        mut refs: Refs,
        cx: Cx,
    ) -> anyhow::Result<pb::RunReply> {
        let run = run_from_pb(request)?;
        let ours = run::Handle::new(refs.take(Some(run.run))?);
        let driver = self.driver.clone();
        let key = run.target.addr.clone();
        let plugin = self.of.plugin.clone();
        let arms = self.arms_run_clock;
        let body = |stop: Stop| async move {
            super::run::run(&*driver, arms, run, ours, plugin, stop).await
        };
        call::spawn(&self.of, "run", key, cx, body).await
    }
}
