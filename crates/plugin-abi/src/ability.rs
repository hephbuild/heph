//! Abilities: what the author of a component opts into.
//!
//! The generator writes one trait for each ability of a kind of component. A component lists the ones
//! it has in its main trait, and implements each of them:
//!
//! ```ignore
//! impl driver::Driver for Compile {
//!     type Abilities = With<driver::ability::Preflight>;
//!     …
//! }
//! impl driver::Preflight for Compile { … }
//! ```
//!
//! The list and the `impl`s are held to each other by the compiler, in both directions, so neither
//! can be forgotten (`ability_refusals_tests.rs` has each mistake). heph is told only what is listed, and
//! never calls the rest.

use crate::feature::{Feature, Features};
use std::marker::PhantomData;

/// A list of abilities, for a component's `type Abilities`: `With<A>`, or `With<A, With<B>>` for two.
/// A component without any says `()`.
#[derive(Debug)]
pub struct With<Ability, Rest = ()>(PhantomData<fn() -> (Ability, Rest)>);

/// The list has the ability `A`. Generated.
#[diagnostic::on_unimplemented(
    message = "the ability `{A}` is implemented, but `type Abilities` does not list it",
    label = "heph would never call this",
    note = "list it in the `impl` of the component's main trait: `type Abilities = With<{A}>;`"
)]
pub trait Lists<A> {}

/// One component of a plugin, ready to be served. Made by a generated `Entry`.
pub struct Served<Route> {
    /// Its name within the plugin.
    pub name: String,
    /// The abilities that `create`'s reply lists for it, sorted by their bytes.
    pub implements: Vec<&'static str>,
    /// What this component and heph have in common.
    pub features: Features,
    /// Hands an op to the method that serves it: `Fn(Arrived<'_>) -> Answer`.
    pub route: Route,
}

impl<Route> std::fmt::Debug for Served<Route> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Served")
            .field("name", &self.name)
            .field("implements", &self.implements)
            .finish_non_exhaustive()
    }
}

/// The names of the abilities whose slots are filled. `abilities` is the sorted list of the kind, and
/// `slots` has one place for each.
#[doc(hidden)]
pub fn listed<Slot, const N: usize>(
    slots: &[Option<Slot>; N],
    abilities: &[&'static Feature; N],
) -> Vec<&'static str> {
    let both = slots.iter().zip(abilities);
    both.filter(|(slot, _)| slot.is_some())
        .map(|(_, ability)| ability.name)
        .collect()
}

/// Empties the slots of what is off on the connection, and says what is left: the names, and the
/// features of the component.
#[doc(hidden)]
pub fn agreed<Slot, const N: usize>(
    slots: &mut [Option<Slot>; N],
    abilities: &[&'static Feature; N],
    connection: &Features,
) -> (Vec<&'static str>, Features) {
    for (slot, ability) in slots.iter_mut().zip(abilities) {
        if !connection.has(ability) {
            *slot = None;
        }
    }
    let on = slots.iter().zip(abilities);
    let on = on.filter_map(|(slot, ability)| slot.is_some().then_some(*ability));
    (listed(slots, abilities), connection.with_abilities(on))
}
