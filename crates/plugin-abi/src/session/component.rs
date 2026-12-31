//! A component of a plugin: an object whose abilities are its own.
//!
//! The list of its abilities crosses once, in the reply to `create`. Both sides make its [`Line`]
//! from that list, so that an ability is on for both of them or for neither.

use super::{Answer, Arrived, Line, Own, Remote, Shared, serve};
use crate::feature::{BadAbility, Fault, Feature};
use crate::op::Terms;
use std::sync::Arc;

impl Line {
    /// The line of one component of this connection. It differs from the connection's only in the
    /// features.
    ///
    /// `abilities` are the abilities of its kind, and `implements` is the list as it crosses.
    fn of_component(
        &self,
        abilities: &[&'static Feature],
        implements: &[impl AsRef<str>],
    ) -> Result<Self, BadAbility> {
        let Shared {
            whole,
            sending,
            receiving,
            root,
        } = &*self.0;
        // The list is checked against what both sides agreed on, because the plugin knows only that.
        let listed = implements.iter().map(AsRef::as_ref);
        let received = (receiving.features).of_component(abilities, listed.clone())?;
        // An ability that only this side does without is no mistake in the list: the plugin does not
        // know what the link lacks.
        let lacks = |name: &str| {
            let mut kind = abilities.iter();
            kind.any(|ability| ability.name == name && !sending.features.has(ability))
        };
        let used = listed.filter(|name| !lacks(name));
        let sent = sending.features.of_component(abilities, used)?;
        let with = |features, terms: &Terms| Terms {
            features,
            ..terms.clone()
        };
        Ok(Self(Arc::new(Shared {
            whole: whole.clone(),
            sending: with(sent, sending),
            receiving: with(received, receiving),
            root: root.clone(),
        })))
    }

    /// A component of this plugin, on the line of the connection. `abilities` is the generated
    /// `ABILITIES` of its kind. The other arguments come from the [`Served`](crate::ability::Served)
    /// that the generated `Entry::serve` made. The `name` and the `implements` of that `Served` go
    /// into the reply to `create`.
    ///
    /// It fails only if that `Entry` was served for another connection than this one.
    pub fn serve_component(
        &self,
        abilities: &[&'static Feature],
        implements: &[&str],
        route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
    ) -> Result<Own, BadAbility> {
        Ok(serve::own(self.of_component(abilities, implements)?, route))
    }
}

impl Remote {
    /// The component of the plugin that this object is, for the generated `Handle` of its kind.
    ///
    /// `abilities` is the generated `ABILITIES` of the kind, and `implements` is the list that came
    /// with the component. If the list is wrong, do not use the component or its plugin: return the
    /// error from the check of [`create`](super::Handshake::create).
    pub fn component(
        self,
        abilities: &[&'static Feature],
        implements: &[impl AsRef<str>],
    ) -> Result<Self, BadAbility> {
        let Self { to, line } = self;
        let line = line.of_component(abilities, implements)?;
        Ok(Self { to, line })
    }

    /// Checks the declaration of this component against its list, for an ability that has details of
    /// its own in the declaration. Either both name the ability or neither does. `there` says whether
    /// the declaration has the details.
    pub fn check_details(&self, ability: &Feature, there: bool) -> Result<(), BadAbility> {
        let listed = self.line.receiving().features.has(ability);
        let fault = match (listed, there) {
            (true, false) => Fault::NoDetails,
            (false, true) => Fault::Unlisted,
            _ => return Ok(()),
        };
        let name = ability.name.to_owned();
        Err(BadAbility { name, fault })
    }
}
