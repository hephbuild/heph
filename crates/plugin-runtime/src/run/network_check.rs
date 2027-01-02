//! A check of a connection by a plugin's driver.

use super::Runners;
use crate::call::Caller;
use anyhow::{Context as _, anyhow, bail};
use hcore::hasync::Cancellable;
use hplugin::diagnostic::Stage;
use hplugin::driver::targetdef::InputOrigin;
use hplugin::driver::{NetworkCheck, NetworkCheckRequest};
use plugin_abi::convert::network_check::{network_check_reply_from_pb, network_check_to_pb};
use plugin_abi::protocol::ops::{driver, run};
use plugin_abi::protocol::pb;
use plugin_abi::session::{Cx, Refs};
use std::future::ready;
use std::sync::Arc;

/// Asks the driver behind `handle`, which heph knows as `name`.
pub(crate) async fn network_check(
    handle: &driver::Handle,
    caller: &Caller,
    name: &str,
    request: NetworkCheckRequest<'_>,
    token: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<NetworkCheck> {
    let target = request.target;
    let addr = &target.addr;
    let runners = target.inputs.iter();
    let runners = runners.filter(|input| input.origin == InputOrigin::Runner);
    let declared = runners.map(|input| (input.origin_id.clone(), input.r#ref.clone()));
    let declared = declared.collect();
    let ours = Arc::new(Ours {
        runners: Runners::declared(declared, request.run_id, addr, name, caller),
    });
    let asked_heph = ours.runners.stops.begin();
    let mut refs = Refs::default();
    let served = ours.clone();
    let line = caller.open.line();
    let position = refs.push(line.serve(move |arrived| run::route(&served, arrived)));
    let pending = match handle.network_check(network_check_to_pb(request, position)?, refs) {
        Ok(pending) => pending,
        Err(absent) => {
            return Ok(NetworkCheck::refused(format!(
                "heph cannot ask the driver `{name}` of the {}: {absent}",
                caller.who()
            )));
        }
    };
    let answered =
        caller.answered_asking(pending, token, Some(&asked_heph), Stage::Run, Some(addr));
    let came = network_check_reply_from_pb(answered.await?).with_context(|| {
        format!(
            "{}: driver `{name}` answered `network_check` with what heph does not take",
            caller.who()
        )
    })?;
    Ok(match (came, ours.runners.failed.get()) {
        // The helper then ran outside the target's runner, if it ran.
        (NetworkCheck::Ran { .. } | NetworkCheck::FromHeph, Some(why)) => {
            let why = why.clone().rebuild();
            NetworkCheck::refused(format!(
                "the check could not run in the target's runner: {why:#}"
            ))
        }
        (came, _) => came,
    })
}

/// heph's end of a check. The plugin has the helper's output and answers with it, so
/// heph takes none here.
struct Ours {
    runners: Runners,
}

const NO_STREAMS: &str = "a network check has no output and no input in heph";

impl run::Run for Ours {
    async fn prepare_exec(
        &self,
        request: pb::PrepareExecRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::PrepareExecReply> {
        self.runners.prepare_exec(request, cx).await
    }

    fn stdout(
        self: Arc<Self>,
        _: &[u8],
        _: Cx,
    ) -> impl Future<Output = anyhow::Result<pb::StdoutReply>> + Send + 'static {
        ready(Err(anyhow!(NO_STREAMS)))
    }

    fn stderr(
        self: Arc<Self>,
        _: &[u8],
        _: Cx,
    ) -> impl Future<Output = anyhow::Result<pb::StderrReply>> + Send + 'static {
        ready(Err(anyhow!(NO_STREAMS)))
    }

    fn event(&self, _: pb::EventRequest, _: Cx) {}

    async fn next_input(
        &self,
        _: pb::NextInputRequest,
        _: Cx,
    ) -> anyhow::Result<pb::NextInputReply> {
        bail!(NO_STREAMS)
    }
}
