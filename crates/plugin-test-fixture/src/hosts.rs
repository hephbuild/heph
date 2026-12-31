//! The plugin hosts, which run other plugins.

use crate::plain::Plain;
use crate::provider::function;
use crate::script::Core;
use anyhow::Context as _;
use host_api::{Adapter, AdapterInfo, ComponentKind, Components, Guest, RequiresError};
use serde_json::{Value as Json, json};
use std::sync::Arc;

/// The host of this name. The script has the steps of `check_requires` and of `start`. Its
/// `functions` names the functions that every guest gets, which are functions of the script.
pub struct Hosts(pub Arc<Core>, pub String);

impl Hosts {
    fn at(&self, method: &str) -> (String, &Json) {
        let at = format!("host.{method} {}", self.1);
        (at, self.0.at(&["hosts", &self.1, method]))
    }
}

impl Adapter for Hosts {
    fn info(&self) -> AdapterInfo {
        let kinds = [ComponentKind::Functions];
        AdapterInfo::new(self.1.clone(), &kinds, "a level")
    }

    /// A reply with `unmet` or `misshapen` refuses the guest. Any other reply, or none, accepts it.
    fn check_requires(&self, plugin: &str, requires: &Json) -> Result<(), RequiresError> {
        let (at, steps) = self.at("check_requires");
        let req = json!({"plugin": plugin, "requires": requires});
        self.0.note(&at, "req", req);
        let failed = |why: anyhow::Error| RequiresError::Misshapen(format!("{why:#}"));
        let said = self.0.play_now(&at, steps).map_err(failed)?;
        let text = |key: &str| said[key].as_str().map(ToOwned::to_owned);
        match (text("unmet"), text("misshapen")) {
            (Some(why), _) => Err(RequiresError::Unmet(why)),
            (_, Some(why)) => Err(RequiresError::Misshapen(why)),
            _ => Ok(()),
        }
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let (at, steps) = self.at("start");
        let files = guest.files.paths()?.map(|path| {
            let text = guest.files.read_text(&path)?;
            Ok(json!([path, text]))
        });
        let files = files.collect::<anyhow::Result<Vec<_>>>()?;
        let entries = guest.files.entries();
        let entries = entries.map(|(kind, path)| json!([kind.key(), path]));
        let req = json!({
            "name": guest.name(), "version": guest.version(), "requires": guest.requires(),
            "entries": entries.collect::<Vec<_>>(), "files": files,
            "options": serde_json::to_value(&guest.options).context("the options")?,
            "root": guest.workspace_root.to_plain(),
        });
        self.0.note(&at, "req", req);
        self.0.play_now(&at, steps)?;
        let mut made = Components::default();
        let (_, names) = self.at("functions");
        for name in names.as_array().into_iter().flatten() {
            let name = String::from_plain(name)?;
            made.functions.push(function(&self.0, name)?);
        }
        Ok(made)
    }
}
