//! What each side says of itself. Nothing else says it: a feature that heph gets, or the lowest
//! number that it speaks, changes here or in the schema.
//!
//! `protocol/heph.txt` beside the ledger records heph's, since a plugin that was built needs what heph
//! once offered for as long as anyone uses it. The tests under `agree` compare the two.

use super::features;
use crate::agree::Hello;
use crate::feature::{Feature, Side};
use crate::ledger::Ledger;
use anyhow::{Context, ensure};
use std::collections::BTreeSet;

/// The lowest number that either side speaks. A higher one of heph's refuses every plugin built
/// before it.
const MIN: u32 = 1;

/// The plugin's features that heph cannot work without. One more refuses every plugin built before
/// it.
const NEEDS: &[&Feature] = &[];

/// heph's hello when nothing is held back: the `full` of an [`Offer`](crate::agree::Offer).
/// `software` is what a plugin's author reads about who is speaking.
pub fn heph_hello(software: impl Into<String>) -> anyhow::Result<Hello> {
    hello(Side::Heph, software.into(), NEEDS)
}

/// The hello of a plugin that is built with this crate, whatever is in the plugin: which components
/// it has is for `create` to say.
///
/// `needs` are the features of heph's that its author cannot do without. An older heph, or one that
/// cannot provide them over this link, refuses the plugin and says why.
pub fn plugin_hello(software: impl Into<String>, needs: &[&Feature]) -> anyhow::Result<Hello> {
    hello(Side::Plugin, software.into(), needs)
}

fn hello(side: Side, software: String, needs: &[&Feature]) -> anyhow::Result<Hello> {
    let ledger = Ledger::parse(include_str!("../../protocol/ledger.txt"))
        .context("reading the ledger of the protocol's numbers")?;
    let max = ledger.newest();
    let digests = ledger
        .digests(MIN, max)
        .with_context(|| format!("the ledger has no numbers {MIN} to {max}"))?;
    for Feature { name, side: of, .. } in needs {
        let who = side.word();
        ensure!(
            *of != side,
            "{who} cannot need `{name}`, which is a feature of its own"
        );
    }
    // A name may be there only once.
    let needs: BTreeSet<&str> = needs.iter().map(|feature| feature.name).collect();
    let own = features::ALL.iter().filter(|f| f.side == side);
    Ok(Hello {
        min: MIN,
        max,
        digests,
        provides: own.map(|f| f.name.to_owned()).collect(),
        needs: needs.into_iter().map(str::to_owned).collect(),
        software,
        refusal: String::new(),
    })
}
