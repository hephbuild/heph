//! The same plugin with a minimum: it needs one of the features that depend on the link.

use super::plugin;
use plugin_abi::agree::{Feature, Hello};
use plugin_abi::link::{Answer, Link, Plugin, PortFns};
use plugin_abi::protocol::{PluginProtocol, features};
use plugin_abi::session;

/// The features that a link may be unable to carry.
pub const LINKED: [&Feature; 3] = [
    &features::ARTIFACT_LOCAL_PATH,
    &features::PLUGIN_ASSETS,
    &features::RUN_ATTACHED,
];

fn hello(feature: usize) -> Hello {
    plugin::hello(LINKED.get(feature..=feature).expect("a feature"))
}

/// A plugin that needs the feature at index `FEATURE` of [`LINKED`].
#[derive(Debug)]
pub enum Needy<const FEATURE: usize> {}

impl<const FEATURE: usize> Plugin for Needy<FEATURE> {
    fn accept(theirs: &[u8], _: Link, functions: PortFns) -> Answer {
        plugin::accept(&hello(FEATURE), theirs, functions)
    }

    fn refuse(why: &str) -> Vec<u8> {
        session::refuse(&hello(FEATURE), why)
    }

    fn error(text: &str) -> Vec<u8> {
        session::encode_error::<PluginProtocol>(text)
    }
}
