//! What `heph tool plugin list` and `check` say of a plugin's connection: which
//! protocol number it and this heph speak, and which features are off.

use crate::engine::plugin_host::MissingHost;
use crate::engine::{FeatureOff, PluginConnection, PluginInfo, RefusedPlugin};
use crate::pluginbuildfile::scripted::PluginEvalFailed;

/// Every feature that both sides have is on, or none is needed.
pub const OK: &str = "ok";
/// The plugin is loaded, and at least one feature is off.
pub const PARTIAL: &str = "partial";
/// The plugin is not loaded: this heph refuses it.
pub const REFUSED: &str = "refused";
/// The plugin is not loaded, for another reason than a refusal.
pub const FAILED: &str = "failed";

/// The worst of the plugin's connections.
pub fn status(p: &PluginInfo) -> &'static str {
    let mut states = p.connections.iter().map(|(_, c)| state(c));
    states.find(|state| *state != OK).unwrap_or(OK)
}

/// The status of one connection.
pub fn state(c: &PluginConnection) -> &'static str {
    match c.off.is_empty() {
        true => OK,
        false => PARTIAL,
    }
}

/// The connection that `host` made with the plugin.
pub fn on_host<'a>(p: &'a PluginInfo, host: &str) -> Option<&'a PluginConnection> {
    let mut connections = p.connections.iter();
    connections.find(|(h, _)| h == host).map(|(_, c)| c)
}

/// Why a plugin did not load or evaluate.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct ErrorRow {
    /// The failing statement, `@<name>/<relpath>:<line>`, when the error has
    /// one.
    at: Option<String>,
    /// The module that failed, `@<name>/<relpath>`, for an evaluation error.
    module: Option<String>,
    /// The host that it runs on and whose plugin the config lacks, `{host,
    /// plugin, url}`; `null` for any other error.
    missing_host: Option<MissingHostRow>,
    /// The whole message. Its wording is not contract.
    message: String,
}

/// A host whose plugin is not in the config.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct MissingHostRow {
    /// `<plugin>.<local>`.
    host: String,
    /// The plugin to add.
    plugin: String,
    /// Its manifest's url without userinfo or query, for `heph tool plugin
    /// add`; `null` when nobody says it.
    url: Option<String>,
}

impl From<&MissingHost> for MissingHostRow {
    fn from(it: &MissingHost) -> Self {
        Self {
            host: it.host.clone(),
            plugin: it.plugin.clone(),
            url: it.url.clone(),
        }
    }
}

impl ErrorRow {
    /// The row of `e`, which `message` words.
    pub fn new(e: &anyhow::Error, message: String) -> Self {
        // Under a memoizer's nesting, which `chain()` does not see into.
        let typed = hcore::hmemoizer::downcast_chain_ref::<PluginEvalFailed>(e);
        Self {
            at: typed.and_then(|t| t.at().map(str::to_owned)),
            module: typed.and_then(|t| t.module().map(str::to_owned)),
            missing_host: hcore::hmemoizer::downcast_chain_ref::<MissingHost>(e)
                .map(MissingHostRow::from),
            message,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Which numbers of heph's plugin protocol the two sides speak.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct ProtocolRow {
    /// The number in use.
    picked: u32,
    /// The lowest and the highest number the plugin speaks.
    plugin: Vec<u32>,
    /// The lowest and the highest number this heph speaks.
    heph: Vec<u32>,
}

/// The features of the connection, each list sorted by name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct FeaturesRow {
    /// Those in use, an open set.
    on: Vec<String>,
    /// Those that are not, and why: with one here, `status` is `partial`.
    off: Vec<FeatureOffRow>,
    /// Those in use that a component of the plugin does without. No upgrade
    /// changes that, so they do not count for `status`.
    not_implemented: Vec<NotImplementedRow>,
}

/// A feature that is off.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct FeatureOffRow {
    /// The feature's name.
    name: String,
    /// The side that provides it, `heph` or `plugin`.
    side: &'static str,
    /// The reason's code, `predates`; an open set.
    reason: &'static str,
    /// The side whose upgrade turns it on, `heph` or `plugin`; `null` for
    /// neither.
    upgrade: Option<&'static str>,
    /// With the reason `differs`, the first number the two define differently;
    /// `null` with any other.
    differs_at: Option<u32>,
    /// What comes of it. `null` for a feature this heph does not know. Its
    /// wording is not contract.
    effect: Option<&'static str>,
}

/// A feature some components of the plugin do without.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct NotImplementedRow {
    /// The feature's name.
    name: &'static str,
    /// The full names of those components.
    components: Vec<String>,
    /// What comes of it. Its wording is not contract.
    effect: &'static str,
}

/// Why a plugin is not loaded.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct RefusedRow {
    /// The reason's code, `built_before_protocol`; an open set.
    reason: &'static str,
    /// The feature it is about; `null` when it is about none.
    feature: Option<String>,
    /// The side whose upgrade helps, `heph` or `plugin`; `null` for neither.
    upgrade: Option<&'static str>,
    /// What is wrong and what to do. Its wording is not contract.
    message: String,
}

impl RefusedRow {
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl From<&RefusedPlugin> for RefusedRow {
    fn from(p: &RefusedPlugin) -> Self {
        Self {
            reason: p.reason(),
            feature: p.feature().map(str::to_owned),
            upgrade: p.upgrade(),
            message: p.message().to_owned(),
        }
    }
}

impl From<&PluginConnection> for ProtocolRow {
    fn from(c: &PluginConnection) -> Self {
        let spoken = &c.spoken;
        Self {
            picked: spoken.picked,
            plugin: vec![spoken.plugin.0, spoken.plugin.1],
            heph: vec![spoken.heph.0, spoken.heph.1],
        }
    }
}

impl FeatureOffRow {
    fn new(f: &FeatureOff, c: &PluginConnection) -> Self {
        Self {
            name: f.name.clone(),
            side: f.side.word(),
            reason: f.reason.code(),
            upgrade: f.upgrade(c.host.as_ref()),
            differs_at: f.differs_at(),
            effect: f.effect,
        }
    }
}

impl From<&PluginConnection> for FeaturesRow {
    fn from(c: &PluginConnection) -> Self {
        let not_implemented = c.not_implemented.iter().map(|n| NotImplementedRow {
            name: n.feature.name,
            components: n.components.clone(),
            effect: n.feature.effect,
        });
        Self {
            on: c.on.clone(),
            off: c.off.iter().map(|f| FeatureOffRow::new(f, c)).collect(),
            not_implemented: not_implemented.collect(),
        }
    }
}

/// The number in use, and heph's highest where that is another: `9 (heph: 13)`.
pub fn protocol_text(c: &PluginConnection) -> String {
    let (picked, highest) = (c.spoken.picked, c.spoken.heph.1);
    match picked == highest {
        true => format!("protocol {picked}"),
        false => format!("protocol {picked} (heph: {highest})"),
    }
}

/// One line for each feature that is off: its name, why, what comes of it and
/// what to do. `plugin` is its name and version. The names are padded to one
/// width.
pub fn off_text(c: &PluginConnection, plugin: &str) -> Vec<String> {
    // The name can be the plugin's word.
    let names: Vec<String> = (c.off.iter())
        .map(|f| f.name.escape_debug().to_string())
        .collect();
    let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let lines = c.off.iter().zip(&names);
    lines
        .map(|(f, name)| format!("{name:<width$}  {}", f.said(plugin, c.host.as_ref())))
        .collect()
}
