//! Serves heph's calls to an exec runner.

use super::call::{self, Stop};
use super::components::Components;
use super::drops::Held;
use super::runtime::{self, Component};
use hexecrunner::registry::{ExecRunner, RunnerCtx};
use plugin_abi::ability::With;
use plugin_abi::convert::runner as convert;
use plugin_abi::protocol::ops::runner::{self, ability};
use plugin_abi::protocol::pb;
use plugin_abi::session::Cx;
use std::sync::Arc;

pub(super) fn serve(runner: Arc<dyn ExecRunner>, to: &mut Components<'_>) -> anyhow::Result<()> {
    let (name, of) = to.named("runner", || Ok(runner.name().to_owned()))?;
    let declared = of.declares(|| convert::Declared::of(&*runner))?;
    // A runner that panics here is declared with a route. The caller that asks for the route then gets
    // the panic as an error.
    let has_route = of.says("host_route", || runner.host_route().is_some());
    let has_route = has_route.unwrap_or(true);
    let runner = Held::new(&of, "drop", runner);
    let mut entry = runner::Entry::new(name, Served { runner, of });
    if !has_route {
        entry = entry.without_host_route();
    }
    let served = entry.serve(to.features());
    to.add(
        convert::runner_decl_to_pb(declared),
        &runner::ABILITIES,
        served,
    )
}

struct Served {
    runner: Held<Arc<dyn ExecRunner>>,
    of: Component,
}

impl runner::Runner for Served {
    type Abilities = With<ability::HostRoute, With<ability::Network, With<ability::Start>>>;

    async fn prepare(
        &self,
        request: pb::RunnerPrepareRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::RunnerPrepareReply> {
        let convert::Prepare {
            request_id,
            environment,
            command,
            tty,
        } = convert::prepare_from_pb(request)?;
        let (runner, addr) = (self.runner.clone(), environment.addr.format());
        let key = addr.clone();
        // An environment that this call starts also serves later calls, so the call's token must not end
        // it. It does not: nothing cancels the token once the call has its answer.
        let body = |stop: Stop| async move {
            let mut ctx = ctx(&addr, &environment, &stop);
            ctx.request_id = request_id.as_deref();
            ctx.tty = tty;
            convert::prepare_reply_to_pb(runner.prepare(&ctx, command).await?)
        };
        call::spawn(&self.of, "prepare", key, cx, body).await
    }

    async fn shutdown(&self, _: pb::ShutdownRequest, _: Cx) -> anyhow::Result<pb::ShutdownReply> {
        let runner = self.runner.clone();
        // The author's `shutdown` is not async. It may block, also on a runtime of its own.
        let body = async move {
            tokio::task::block_in_place(|| runner.shutdown());
            Ok(pb::ShutdownReply::default())
        };
        runtime::spawn(&self.of, "shutdown", "", body).await
    }
}

impl runner::HostRoute for Served {
    async fn host_route(
        &self,
        request: pb::HostRouteRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::HostRouteReply> {
        let convert::HostRoute {
            environment,
            endpoint,
        } = convert::host_route_from_pb(request)?;
        let (runner, addr) = (self.runner.clone(), environment.addr.format());
        let key = addr.clone();
        let body = |stop: Stop| async move {
            let ctx = ctx(&addr, &environment, &stop);
            convert::host_route_reply_to_pb(runner.route_to_client(&ctx, &endpoint).await)
        };
        call::spawn(&self.of, "route_to_client", key, cx, body).await
    }
}

/// Every runner has it: the answer of an author who gives none says so.
impl runner::Network for Served {
    async fn network(
        &self,
        request: pb::RunnerNetworkRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::RunnerNetworkReply> {
        let environment = convert::network_from_pb(request)?;
        let (runner, addr) = (self.runner.clone(), environment.addr.format());
        let key = addr.clone();
        let body = |stop: Stop| async move {
            let ctx = ctx(&addr, &environment, &stop);
            convert::network_reply_to_pb(runner.network(&ctx).await?)
        };
        call::spawn(&self.of, "network", key, cx, body).await
    }
}

/// Every runner has it. An author who has nothing to start does nothing.
impl runner::Start for Served {
    async fn start(
        &self,
        request: pb::RunnerStartRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::RunnerStartReply> {
        let environment = convert::start_from_pb(request)?;
        let (runner, addr) = (self.runner.clone(), environment.addr.format());
        let key = addr.clone();
        let body = |stop: Stop| async move {
            runner.start(&ctx(&addr, &environment, &stop)).await?;
            Ok(pb::RunnerStartReply::default())
        };
        call::spawn(&self.of, "start", key, cx, body).await
    }
}

/// `addr` is the formatted address of the environment.
fn ctx<'a>(addr: &'a str, of: &'a convert::Environment, stop: &'a Stop) -> RunnerCtx<'a> {
    let mut ctx = RunnerCtx::new(addr, &of.fingerprint, &of.config, stop);
    ctx.visible_dirs = &of.visible_dirs;
    ctx
}
