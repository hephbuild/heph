//! A plugin that starts a process when it is created, for `library_end.rs`,
//! which loads it as a real library. Cargo builds it as an example.
//!
//! The test runs in the same process, so its options name file descriptors:
//! - `process`: the socket the started `cat` reads from and writes to;
//! - `gate`, optional: the plugin's hook finishes once this socket's other end
//!   is closed.

use anyhow::Context as _;
use hplugin::hook::Hook;
use plugin_sdk::stabby::abi::{DynFunctionRegistry, NamedHook, PluginComponents};
use plugin_sdk::stabby::{create_entry, make_dyn_hook};
use process::{socket, start_cat};
use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

mod process;

plugin_sdk::export_host_entries!();

#[stabby::export]
pub extern "C" fn heph_plugin_create(
    cfg: stabby::vec::Vec<u8>,
    _functions: DynFunctionRegistry,
) -> PluginComponents {
    create_entry(&cfg, |cfg| {
        let process = socket(&cfg.options, "process")?;
        start_cat(process.context("the option `process`")?)?;
        let hook = GatedHook(socket(&cfg.options, "gate")?);
        let mut components = PluginComponents::empty();
        components.hooks.push(NamedHook {
            name: "gated".into(),
            hook: make_dyn_hook(Arc::new(hook)),
        });
        Ok(components)
    })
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
