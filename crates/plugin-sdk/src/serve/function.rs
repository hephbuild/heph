//! Serves heph's calls to a function, and lets this plugin call the functions of any plugin through
//! heph.

use super::components::Components;
use super::connection::Connection;
use super::drops::Held;
use super::runtime::{self, Component};
use crate::callback_error::callback_error;
use anyhow::Context as _;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, FunctionCaller, PluginFn, PluginFnDef};
use plugin_abi::convert::addr::package_from_pb;
use plugin_abi::convert::function::{
    Call, CallOther, call_from_pb, call_other_to_pb, outcome_of_other_from_pb, outcome_to_pb,
    plugin_fn_to_pb,
};
use plugin_abi::protocol::ops::function;
use plugin_abi::protocol::pb;
use plugin_abi::session::Cx;
use std::path::PathBuf;
use std::sync::Arc;

pub(super) fn serve(def: PluginFnDef, to: &mut Components<'_>) -> anyhow::Result<()> {
    let (name, decl, func) = plugin_fn_to_pb(def)?;
    let of = to.component("function", &name);
    let root = to.workspace_root.to_owned();
    let served = Served {
        func: Held::new(&of, "drop", func),
        name: name.as_str().into(),
        root,
        of,
    };
    let entry = function::Entry::new(name, served);
    to.add(decl, &function::ABILITIES, entry.serve(to.features()))
}

struct Served {
    func: Held<Arc<dyn PluginFn>>,
    name: Arc<str>,
    root: PathBuf,
    of: Component,
}

impl function::Function for Served {
    type Abilities = ();

    async fn call(&self, request: pb::CallRequest, _: Cx) -> anyhow::Result<pb::CallReply> {
        let Call {
            request_id: _,
            package,
            args,
        } = call_from_pb(request)?;
        let (func, name, root) = (self.func.clone(), self.name.clone(), self.root.clone());
        let body = async move {
            let ctx = FnCallContext::new(package.as_str(), &root);
            let outcome = func.call(&ctx, args).await;
            let reply = outcome.and_then(outcome_to_pb);
            reply.with_context(|| format!("plugin function {name:?}"))
        };
        // The key is empty because the message of a panic already names the function.
        runtime::spawn(&self.of, "call_function", "", body).await
    }
}

/// Calls any function that heph has, over one connection.
pub(super) struct Functions(pub(super) Arc<Connection>);

#[async_trait::async_trait]
impl FunctionCaller for Functions {
    /// heph gives the function its own workspace root, whatever `ctx` says.
    async fn call(
        &self,
        plugin: &str,
        name: &str,
        ctx: &FnCallContext<'_>,
        args: FnArgs,
    ) -> anyhow::Result<FnOutcome> {
        let failed = |why| callback_error(&format!("{plugin}.{name}"), None, why);
        let request = || {
            call_other_to_pb(CallOther {
                plugin: plugin.to_owned(),
                function: name.to_owned(),
                call: Call {
                    request_id: None,
                    package: package_from_pb(ctx.pkg.to_owned(), "the package of a call")?,
                    args,
                },
            })
        };
        let request = request().map_err(failed)?;
        let reply = self.0.heph.call_function(request).await;
        // The outcome holds what the function declared. The caller passes it on with
        // `FnOutcome::absorb`.
        reply.and_then(outcome_of_other_from_pb).map_err(failed)
    }
}
