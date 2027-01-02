//! Serves heph's calls to a driver.

use super::call::{self, Stop};
use super::components::Components;
use super::drops::Held;
use super::runs::CanAsk;
use super::runtime::Component;
use anyhow::Context as _;
use hdriver_support::driver_managed::ManagedDriver;
use hplugin::driver::{ApplyTransitiveRequest, ConfigRequest, ParseRequest};
use plugin_abi::ability::With;
use plugin_abi::convert::def::{target_def_from_heph, target_def_to_pb};
use plugin_abi::convert::network_check::{network_check_from_pb, network_check_reply_to_pb};
use plugin_abi::convert::run::run_from_pb;
use plugin_abi::convert::spec::{sandbox_from_pb, target_spec_from_pb_without_source};
use plugin_abi::convert::value::driver_schema_to_pb;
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

/// What the driver declares in the reply to `create`. If the author's code fails, the schema is empty
/// and each other value is the default of the driver trait.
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

struct Served {
    driver: Held<Arc<dyn ManagedDriver>>,
    /// The value that heph got in the reply to `create`. heph uses it to time a run.
    arms_run_clock: bool,
    of: Component,
}

// Each method hands its work to the plugin's runtime before its first `await`.
impl driver::Driver for Served {
    type Abilities = With<driver::ability::NetworkCheck>;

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
        // Refuse an absent `transitive`: it would add nothing and look like a success.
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

/// Every driver has it. The SDK cannot see whether an author wrote an answer.
impl driver::NetworkCheck for Served {
    async fn network_check(
        &self,
        request: pb::NetworkCheckRequest,
        mut refs: Refs,
        cx: Cx,
    ) -> anyhow::Result<pb::NetworkCheckReply> {
        let asked = network_check_from_pb(request)?;
        let ours = Arc::new(run::Handle::new(refs.take(Some(asked.run))?));
        let driver = self.driver.clone();
        let key = asked.target.addr.clone();
        let body = |stop: Stop| async move {
            let mut id = String::new();
            let _can_ask = CanAsk::of(&mut id, &asked.target, &ours);
            let came = driver.check_network(asked.request(&id), &stop).await?;
            network_check_reply_to_pb(came)
        };
        call::spawn(&self.of, "check_network", key, cx, body).await
    }
}
