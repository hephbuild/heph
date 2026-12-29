//! A plugin that starts a process when it is created, for `library_end.rs`,
//! which loads it as a real library. Cargo builds it as an example.
//!
//! The test runs in the same process, so its options name file descriptors:
//! - `process`: the socket the started `cat` reads from and writes to;
//! - `gate`, optional: the plugin's hook finishes once this socket's other end
//!   is closed;
//! - `is_a_host`, optional: the plugin has the host `here` instead of the hook. A guest starts a process
//!   too, for its own option `process`.

use anyhow::Context as _;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::hook::Hook;
use plugin_sdk::host::{Adapter, AdapterInfo, ComponentKind, Components, Guest, RequiresError};
use plugin_sdk::{CreateCx, Plugin, PluginDef, async_trait};
use process::{socket, start_cat};
use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

mod process;

plugin_sdk::export!(PluginDef::new(build));

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let process = socket(&cx.options, "process")?;
    start_cat(process.context("the option `process`")?)?;
    if cx.options.contains_key("is_a_host") {
        return Ok(Plugin::new().adapter(Arc::new(Here)));
    }
    let hook = GatedHook(socket(&cx.options, "gate")?);
    Ok(Plugin::new().hook(Arc::new(hook)))
}

struct Here;

impl Adapter for Here {
    fn info(&self) -> AdapterInfo {
        let kinds = [ComponentKind::Functions];
        AdapterInfo::new("here", &kinds, "anything")
    }

    fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
        Ok(())
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let process = socket(&guest.options, "process")?;
        start_cat(process.context("the option `process`")?)?;
        let signature = FnSignature::returning(ParamType::Any);
        let mut made = Components::default();
        let nothing = PluginFnDef::new("nothing", signature, Arc::new(Nothing));
        made.functions.push(nothing);
        Ok(made)
    }
}

struct Nothing;

#[async_trait]
impl PluginFn for Nothing {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::Null().into())
    }
}

struct GatedHook(Option<UnixStream>);

impl Hook for GatedHook {
    fn name(&self) -> String {
        "gated".to_owned()
    }
    fn on_event(&self, _: &hcore::events::BuildEvent) {}
    fn on_close(&self) {
        if let Some(mut gate) = self.0.as_ref() {
            drop(gate.read(&mut [0]));
        }
    }
}
