//! What `ops.rs` has for a component beside its ops: the list of its abilities as a type, which the
//! compiler holds to what the author implements, and `Entry`, which registers a component with them.
//!
//! The runtime is `plugin_abi::ability`.

#![allow(
    clippy::let_underscore_must_use,
    reason = "writing into a `String` cannot fail"
)]

use crate::codec::{camel, constant};
use crate::model::{Feature, Object, Op, Protocol};
use buffa_codegen::idents::escape_mod_ident;
use std::fmt::Write as _;

/// One ability of a component.
pub(crate) struct Ability<'a> {
    pub(crate) feature: &'a Feature,
    /// Its place among the component's abilities, sorted by name. Its slot has the same place.
    pub(crate) at: usize,
    /// Its ops that the newest number still has. An ability with none cannot be implemented.
    pub(crate) ops: Vec<&'a Op>,
}

impl Ability<'_> {
    /// `preflight`.
    pub(crate) fn name(&self) -> &str {
        let name = self.feature.name.as_str();
        name.rsplit('.').next().unwrap_or(name)
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.ops.is_empty()
    }
}

/// The abilities of a component, sorted by name. Empty for an object that is not a component.
pub(crate) fn of<'a>(protocol: &'a Protocol, object: &Object) -> Vec<Ability<'a>> {
    if !object.component {
        return Vec::new();
    }
    let abilities = protocol.abilities(&object.name).into_iter().enumerate();
    let ops_of = |feature: &Feature| {
        let ops = protocol.ops.values();
        ops.filter(|op| op.life.feature.as_ref() == Some(&feature.name))
            .filter(|op| op.life.live_at(protocol.top))
            .collect()
    };
    abilities
        .map(|(at, feature)| Ability {
            feature,
            at,
            ops: ops_of(feature),
        })
        .collect()
}

/// `mod ability`, `ABILITIES`, and `trait Abilities` with its `impl`s.
pub(crate) fn lists(out: &mut String, object: &Object, abilities: &[Ability]) {
    let (name, module) = (&object.name, escape_mod_ident(&object.name));
    let live: Vec<&Ability> = abilities.iter().filter(|a| a.is_live()).collect();
    if !live.is_empty() {
        let _ = write!(
            out,
            "\n    /// The abilities that a `{name}` can have, for its `type Abilities`.\n    \
             pub mod ability {{\n"
        );
        for (nth, ability) in live.iter().enumerate() {
            let _ = write!(
                out,
                "{}        /// `{}`: to implement [`{ty}`](super::{ty}).\n        \
                 #[derive(Debug)]\n        pub enum {ty} {{}}\n",
                if nth == 0 { "" } else { "\n" },
                ability.feature.name,
                ty = camel(ability.name()),
            );
        }
        out.push_str("    }\n\n");
        for ability in &live {
            let ty = camel(ability.name());
            for listed in &live {
                let (bound, listed) = (
                    if listed.at == ability.at {
                        String::new()
                    } else {
                        format!(": Lists<ability::{ty}>")
                    },
                    camel(listed.name()),
                );
                let _ = writeln!(
                    out,
                    "    impl<R{bound}> Lists<ability::{ty}> for With<ability::{listed}, R> {{}}"
                );
            }
        }
    }

    let statics: Vec<String> = abilities
        .iter()
        .map(|a| format!("&features::{}", constant(&a.feature.name)))
        .collect();
    let note = if live.is_empty() {
        format!("no ability of a `{name}` exists: it is `()`")
    } else {
        format!("it is `()` for none, or `With<…>` around the types in `{module}::ability`")
    };
    let _ = write!(
        out,
        "\n    /// Every ability of a `{name}`, sorted by name.\n    \
         pub static ABILITIES: [&Feature; {count}] = [{statics}];\n\n    \
         /// For each of [`ABILITIES`] the way to it, where the object has it.\n    \
         type Slots<T> = [Option<fn(&Arc<T>, Arrived<'_>) -> Answer>; {count}];\n\n    \
         /// What a `type Abilities` can be.\n    \
         #[diagnostic::on_unimplemented(\n        \
         message = \"`{{Self}}` is no list of abilities that a `{name}` can have\",\n        \
         label = \"no such list\",\n        \
         note = {note:?}\n    )]\n    \
         pub trait Abilities<T> {{\n        \
         #[doc(hidden)]\n        fn fill(slots: &mut Slots<T>);\n    }}\n\n    \
         impl<T> Abilities<T> for () {{\n        \
         fn fill(_: &mut Slots<T>) {{}}\n    }}\n",
        count = abilities.len(),
        statics = statics.join(", "),
    );
    for ability in live {
        let _ = write!(
            out,
            "\n    impl<T: {ty}, R: Abilities<T>> Abilities<T> for With<ability::{ty}, R> {{\n        \
             fn fill(slots: &mut Slots<T>) {{\n            \
             slots[{at}] = Some(route_{name}::<T>);\n            \
             R::fill(slots);\n        }}\n    }}\n",
            ty = camel(ability.name()),
            at = ability.at,
            name = ability.name(),
        );
    }
}

/// The first item of a component's main trait.
pub(crate) fn associated(object: &Object, abilities: &[Ability]) -> String {
    let example = abilities.iter().find(|a| a.is_live());
    let doc = match example {
        Some(ability) => format!(
            "/// The abilities it has: `()` for none, `With<ability::{ty}>` for one,\n        \
             /// `With<A, With<B>>` for two. Each has to be implemented, and nothing else may be.",
            ty = camel(ability.name())
        ),
        None => format!("/// `()`: no ability of a `{}` exists yet.", object.name),
    };
    format!("        {doc}\n        type Abilities: Abilities<Self>;")
}

/// `Entry`.
pub(crate) fn entry(out: &mut String, protocol: &Protocol, object: &Object, abilities: &[Ability]) {
    let (name, main) = (&object.name, camel(&object.name));
    let _ = write!(
        out,
        "\n    /// A `{name}` to register, with the abilities that it lists.\n    \
         pub struct Entry<T> {{\n        \
         name: String,\n        object: Arc<T>,\n        slots: Slots<T>,\n    }}\n\n    \
         impl<T> std::fmt::Debug for Entry<T> {{\n        \
         fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n            \
         f.debug_struct(\"Entry\")\n                \
         .field(\"name\", &self.name)\n                \
         .field(\"abilities\", &listed(&self.slots, &ABILITIES))\n                \
         .finish_non_exhaustive()\n        }}\n    }}\n\n    \
         impl<T: {main}> Entry<T> {{\n        \
         /// `name` is its name within the plugin.\n        \
         pub fn new(name: impl Into<String>, object: T) -> Self {{\n            \
         let mut slots: Slots<T> = [None; {count}];\n            \
         <T::Abilities as Abilities<T>>::fill(&mut slots);\n            \
         Self {{\n                \
         name: name.into(),\n                object: Arc::new(object),\n                slots,\n            \
         }}\n        }}\n",
        count = abilities.len(),
    );
    let live = || abilities.iter().filter(|a| a.is_live());
    for ability in live() {
        let _ = write!(
            out,
            "\n        /// Takes the ability `{feature}` back, where the plugin's options rule it out. Without it,\n        \
             /// {effect}.\n        \
             #[must_use]\n        \
             pub fn without_{name}(mut self) -> Self {{\n            \
             self.slots[{at}] = None;\n            self\n        }}\n",
            feature = ability.feature.name,
            effect = ability.feature.effect,
            name = ability.name(),
            at = ability.at,
        );
    }
    let mut arms = String::new();
    for ability in live() {
        // The ops of older numbers too: `route` knows which numbers have each of them.
        let line = ability.ops.iter().flat_map(|op| protocol.line(op));
        let ids: Vec<String> = line.map(|op| op.id.to_string()).collect();
        let _ = write!(
            arms,
            "                    {ids} => match slots[{at}] {{\n                        \
             Some(route) => route(&object, arrived),\n                        \
             None => arrived.unknown(),\n                    }},\n",
            ids = ids.join(" | "),
            at = ability.at,
        );
    }
    let _ = write!(
        out,
        "\n        /// Ready to be served on a connection. What is off there it no longer lists, and an op of\n        \
         /// it is as unknown as one that never was.\n        \
         pub fn serve(\n            self,\n            connection: &Features,\n        \
         ) -> Served<impl Fn(Arrived<'_>) -> Answer + Send + Sync + use<T>> {{\n            \
         let Self {{\n                name,\n                object,\n                mut slots,\n            }} = self;\n            \
         let (implements, features) = agreed(&mut slots, &ABILITIES, connection);\n            \
         Served {{\n                name,\n                implements,\n                features,\n                \
         route: move |arrived: Arrived<'_>| match arrived.op() {{\n{arms}                    \
         _ => route(&object, arrived),\n                }},\n            }}\n        }}\n    }}\n"
    );
}
