//! What heph fails a plugin's call with. The error can be another plugin's, in that one's words, so
//! every secret that heph knows is taken out of it, as out of a plugin's log line ([`live_needles`]).
//!
//! The values that a request has beside those are not here. That is the secret of a run's own listener,
//! and a failed run crosses only as its record, which the engine has blanked of them.

use crate::logs::live_needles;
use buffa::Message as _;
use hdriver_support::redact::redact_str;
use plugin_abi::convert1::diag::errors::error_from_heph;
use plugin_abi::feature::Features;
use plugin_abi::protocol::PluginProtocol;
use plugin_abi::session::error::Blank;
use plugin_abi::session::{Protocol, Schema};

/// [`PluginProtocol`] as heph's end of a connection speaks it.
#[derive(Debug)]
pub(crate) enum HephProtocol {}

impl Protocol for HephProtocol {
    const SCHEMA: &'static Schema = &Schema {
        // The first is for a failure that has no line yet, such as a panic in heph's own code.
        write_error: write,
        write_heph_error: write,
        ..*PluginProtocol::SCHEMA
    };
}

fn write(error: &anyhow::Error, features: &Features) -> Vec<u8> {
    blanked(|blank| error_from_heph(error, features, blank)).encode_to_vec()
}

/// Calls `writes` with what takes the secrets out of a text, or with nothing while heph knows none.
pub(crate) fn blanked<T>(writes: impl FnOnce(Option<Blank<'_>>) -> T) -> T {
    match live_needles() {
        Some(needles) => writes(Some(&|text| *text = redact_str(&needles, text))),
        None => writes(None),
    }
}
