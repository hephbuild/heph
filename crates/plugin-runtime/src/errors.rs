//! The errors with which heph fails a plugin's call. An error can hold the words of another plugin. So
//! heph removes every secret that it knows from the text, as it does for a plugin's log line
//! ([`live_needles`]).
//!
//! One secret is not known here: the secret of a run's own listener, which belongs to one request. A
//! failed run crosses to the plugin only as its record, and the engine has already removed that secret
//! from the record.

use crate::logs::live_needles;
use buffa::Message as _;
use hdriver_support::redact::redact_str;
use plugin_abi::convert::diag::errors::error_from_heph;
use plugin_abi::feature::Features;
use plugin_abi::protocol::PluginProtocol;
use plugin_abi::session::error::Blank;
use plugin_abi::session::{Protocol, Schema};

/// [`PluginProtocol`] as heph's end of a connection speaks it.
#[derive(Debug)]
pub(crate) enum HephProtocol {}

impl Protocol for HephProtocol {
    const SCHEMA: &'static Schema = &Schema {
        // `write_error` is for a failure without a connection's line, such as a panic in heph's own
        // code.
        write_error: write,
        write_heph_error: write,
        ..*PluginProtocol::SCHEMA
    };
}

fn write(error: &anyhow::Error, features: &Features) -> Vec<u8> {
    blanked(|blank| error_from_heph(error, features, blank)).encode_to_vec()
}

/// Calls `writes` with a function that removes the secrets from a text, or with `None` while heph knows
/// no secret.
pub(crate) fn blanked<T>(writes: impl FnOnce(Option<Blank<'_>>) -> T) -> T {
    match live_needles() {
        Some(needles) => writes(Some(&|text| *text = redact_str(&needles, text))),
        None => writes(None),
    }
}
