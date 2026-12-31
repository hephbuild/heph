//! Checks that this heph has what the manifest of a native plugin asks for, before heph has the
//! plugin's library.

use crate::errors::HephProtocol;
use plugin_abi::agree::{NoConnection, Offer, Switches};
use plugin_abi::link::Link;
use plugin_abi::protocol::{Requires, features, heph_hello};
use plugin_abi::session::Protocol as _;

/// heph cannot give what a manifest asks for.
#[derive(Debug)]
pub struct Unmet(pub Box<NoConnection>);

impl std::fmt::Display for Unmet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this heph does not have what the plugin requires")
    }
}

impl std::error::Error for Unmet {}

/// Fails with an [`Unmet`] that says what heph lacks. What `switches` turn off counts as lacking.
pub fn check(requires: &Requires, switches: &Switches) -> anyhow::Result<()> {
    let full = heph_hello("heph")?;
    let offer = Offer {
        full: &full,
        features: features::ALL,
        switches,
        over: HephProtocol::over(Link::C { layer: 1 }),
    };
    Ok(requires.check(&offer).map_err(Unmet)?)
}
