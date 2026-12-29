//! A host whose guests have the provider and the functions that a plugin of this fixture has.

use super::{Targets, functions};
use anyhow::Context as _;
use plugin_sdk::host::{
    Adapter, AdapterInfo, ComponentKind, Components, Guest, RequiresError, Revision,
};
use std::path::PathBuf;

/// A guest's file `code` says how it starts.
pub struct Here;

impl Adapter for Here {
    fn info(&self) -> AdapterInfo {
        let kinds = [ComponentKind::Providers, ComponentKind::Functions];
        AdapterInfo::new("here", &kinds, "a level", Revision::NeverMatters)
    }

    fn check_requires(&self, _: &str, requires: &serde_json::Value) -> Result<(), RequiresError> {
        match requires.as_u64() {
            Some(1) => Ok(()),
            Some(99) => panic!("a panic in check_requires"),
            Some(level) => {
                let why = format!("requires level {level}; this host has 1");
                Err(RequiresError::Unmet(why))
            }
            None => {
                let why = "host.requires must be a number".to_owned();
                Err(RequiresError::Misshapen(why))
            }
        }
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let code = guest.entry(ComponentKind::Providers)?;
        let code = guest.files.read_text(code)?;
        match code.trim() {
            "runs" => {}
            "fails" => anyhow::bail!("no such code"),
            "panics" => panic!("a panic in start"),
            other => {
                // It waits until this file is there.
                let gate = other
                    .strip_prefix("waits for ")
                    .context("the guest's code")?;
                let gate = PathBuf::from(gate);
                while !gate.exists() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
        let mut made = Components::default();
        made.provider = Some(Box::new(Targets::of_a_guest()));
        made.functions = functions(&guest.functions);
        Ok(made)
    }
}
