//! A plugin's function, as heph's own [`PluginFnDef`], and heph's half of the calls that a plugin makes
//! of any plugin's functions.

use crate::call::{Caller, work};
use crate::load::Created;
use anyhow::Context as _;
use hcore::htvalue::signature::FnSignature;
use hplugin::diagnostic::Stage;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, FunctionSlot, PluginFn, PluginFnDef};
use hplugin::function_calls::call_between;
use plugin_abi::convert1::addr::package_from_pb;
use plugin_abi::convert1::function::{
    Call, CallOther, call_other_from_pb, call_to_pb, function_decl_from_pb, outcome_from_pb,
    outcome_of_other_to_pb,
};
use plugin_abi::protocol::ops::function;
use plugin_abi::protocol::pb;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::runtime::Handle;

pub(crate) fn remote(created: Created, decl: pb::FunctionDecl) -> anyhow::Result<PluginFnDef> {
    let Created {
        name,
        remote,
        caller,
    } = created;
    let (signature, doc) = declared(&name, decl)?;
    let handle = function::Handle::new(remote);
    Ok(PluginFnDef {
        name,
        signature,
        doc,
        func: Arc::new(RemoteFn { handle, caller }),
    })
}

/// The signature and the doc that the function `name` declares.
pub(crate) fn declared(
    name: &str,
    decl: pb::FunctionDecl,
) -> anyhow::Result<(FnSignature, String)> {
    function_decl_from_pb(decl).with_context(|| format!("the function `{name}`"))
}

struct RemoteFn {
    // Before `caller`, whose drop can close the connection.
    handle: function::Handle,
    caller: Caller,
}

#[async_trait::async_trait]
impl PluginFn for RemoteFn {
    /// The plugin knows the workspace's root from its start.
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let request = call_to_pb(Call {
            request_id: None,
            package: package_from_pb(ctx.pkg.to_owned(), "the package of a call")?,
            args,
        })?;
        // Nothing can ask it to stop but dropping the call.
        let reply = self.handle.call(request).await;
        let reply = reply.map_err(|why| self.caller.failed_by_itself(why, Stage::Eval))?;
        outcome_from_pb(reply)
    }
}

/// What heph needs to call any function for a plugin.
pub(crate) struct Functions {
    pub(crate) all: Arc<FunctionSlot>,
    pub(crate) workspace_root: PathBuf,
    pub(crate) runtime: Handle,
}

impl Functions {
    /// Fails until every plugin is loaded. What the function declares goes back with its value.
    pub(crate) fn call(
        &self,
        request: pb::CallFunctionRequest,
    ) -> impl Future<Output = anyhow::Result<pb::CallFunctionReply>> + Send + use<> {
        let (all, root) = (self.all.clone(), self.workspace_root.clone());
        work(&self.runtime, async move {
            let CallOther {
                plugin,
                function,
                call,
            } = call_other_from_pb(request)?;
            let ctx = FnCallContext {
                pkg: call.package.as_str(),
                root: &root,
            };
            let func = || anyhow::Ok(all.get()?.resolve(&plugin, &function)?.func.clone());
            // Without the registry from here on: it would outlive its engine.
            let func = func()
                .with_context(|| format!("calling `heph.{plugin}.{function}` from a plugin"))?;
            let outcome = call_between(&plugin, &function, &*func, &ctx, call.args).await;
            outcome.and_then(outcome_of_other_to_pb).with_context(|| {
                format!("host function `{plugin}.{function}` called from a plugin")
            })
        })
    }
}
