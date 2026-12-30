//! A plugin with one host, `lines`, for `tool_plugin_hosts_cli.rs`, which loads it as a real library.
//! Cargo builds it as an example.

// Shown in docs/PLUGINS.md from here:
use plugin_sdk::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use plugin_sdk::host::{Adapter, AdapterInfo, ComponentKind, Components, Guest, RequiresError};
use plugin_sdk::value::{FnSignature, ParamType, Value};
use plugin_sdk::{CreateCx, Plugin, PluginDef, anyhow, async_trait, serde_json};
use std::sync::Arc;

plugin_sdk::export!(PluginDef::new(build));

fn build(_: CreateCx) -> anyhow::Result<Plugin> {
    Ok(Plugin::new().adapter(Arc::new(Lines)))
}

/// A guest is lines of `name = text`. Each becomes a function that returns the text.
struct Lines;

impl Adapter for Lines {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new("lines", &[ComponentKind::Functions], "level 1")
    }

    fn check_requires(&self, _: &str, requires: &serde_json::Value) -> Result<(), RequiresError> {
        match requires.as_u64() {
            Some(1) => Ok(()),
            Some(level) => {
                let why = format!("requires level {level} of text.lines; this one has 1");
                Err(RequiresError::Unmet(why))
            }
            None => {
                let why = format!("host.requires is a number for text.lines, not {requires}");
                Err(RequiresError::Misshapen(why))
            }
        }
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let path = guest.entry(ComponentKind::Functions)?;
        let mut made = Components::default();
        for line in guest.files.read_text(path)?.lines() {
            let Some((name, text)) = line.split_once(" = ") else {
                anyhow::bail!("{path}: no ` = ` in {line:?}");
            };
            let signature = FnSignature::returning(ParamType::String);
            let says = Arc::new(Says(text.to_owned()));
            made.functions.push(PluginFnDef::new(name, signature, says));
        }
        Ok(made)
    }
}

struct Says(String);

#[async_trait]
impl PluginFn for Says {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(self.0.clone()).into())
    }
}
// To here.
