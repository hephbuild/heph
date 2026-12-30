//! A plugin with the host `here`, whose guests have what the plugin of `every_kind.rs` has: its
//! provider, its function and its drivers, each if the guest's manifest lists it.
//!
//! A guest's code is one text, which is in each of its targets. `fails`, `unlisted` and `nothing` are no
//! text: the first does not start, the second has a hook too, and the third has no components.

use hdriver_support::driver_managed::ManagedDriver;
use plugin_sdk::host::{Adapter, AdapterInfo, ComponentKind, Components, Guest, RequiresError};
use plugin_sdk::{CreateCx, Plugin, PluginDef};
use std::sync::Arc;

#[expect(
    dead_code,
    reason = "a guest does not have all that the fixture offers"
)]
mod every;
mod lacks;
use every::{DRIVERS, Makes, every};

plugin_sdk::export!(PluginDef::new(build).says(|hello| lacks::left_out_of(&mut hello.provides)));

fn build(_: CreateCx) -> anyhow::Result<Plugin> {
    Ok(Plugin::new().adapter(Arc::new(Here)))
}

struct Here;

impl Adapter for Here {
    fn info(&self) -> AdapterInfo {
        let kinds = [
            ComponentKind::Providers,
            ComponentKind::Drivers,
            ComponentKind::Functions,
        ];
        AdapterInfo::new("here", &kinds, "level 1")
    }

    #[expect(
        clippy::panic,
        clippy::panic_in_result_fn,
        reason = "a test wants a host that panics"
    )]
    fn check_requires(&self, _: &str, requires: &serde_json::Value) -> Result<(), RequiresError> {
        match requires.as_u64() {
            Some(1) => Ok(()),
            Some(99) => panic!("a panic in check_requires"),
            Some(level) => {
                let why = format!("requires level {level}; this host has 1");
                Err(RequiresError::Unmet(why))
            }
            // As it came, for the test to compare.
            None => Err(RequiresError::Misshapen(format!("no level: {requires}"))),
        }
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let (_, code) = guest.files.entries().next().expect("an entry");
        let code = guest.files.read_text(code)?;
        anyhow::ensure!(code != "fails", "no such code");
        if code == "nothing" {
            return Ok(Components::default());
        }
        let tree = guest.files.assets().next().expect("its asset");
        let every = every(guest.name(), &guest.options, tree.tree()?)?;
        let lists = |kind| guest.entry(kind).is_ok();
        let mut made = Components::default();
        if lists(ComponentKind::Providers) {
            made.provider = Some(Box::new(every::It {
                plugin: every.it.plugin.clone(),
                note: every.it.note.clone(),
                ran: every.it.ran.clone(),
            }));
        }
        if lists(ComponentKind::Drivers) {
            let drivers = DRIVERS
                .map(|name| Box::new(Makes(name, every.it.clone())) as Box<dyn ManagedDriver>);
            made.drivers.extend(drivers);
        }
        if code == "unlisted" {
            made.hooks.push(every.it.clone());
        }
        if lists(ComponentKind::Functions) {
            made.functions.push(every.function);
        }
        Ok(made)
    }
}
