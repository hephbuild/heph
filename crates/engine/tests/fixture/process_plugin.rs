//! A plugin that starts a process when it is created, for `library_end.rs`,
//! which loads it as a real library. Cargo builds it as an example.
//!
//! The test runs in the same process, so its options name file descriptors:
//! - `process`: the socket the started `cat` reads from and writes to;
//! - `gate`, optional: the plugin's hook finishes once this socket's other end
//!   is closed.

use anyhow::Context as _;
use hplugin::hook::Hook;
use plugin_sdk::{CreateCx, Plugin, PluginDef};
use process::{socket, start_cat};
use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

mod process;

plugin_sdk::export!(PluginDef::new(build));

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let process = socket(&cx.options, "process")?;
    start_cat(process.context("the option `process`")?)?;
    let hook = GatedHook(socket(&cx.options, "gate")?);
    Ok(Plugin::new().hook(Arc::new(hook)))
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
