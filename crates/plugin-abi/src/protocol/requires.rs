//! What the manifest of a native plugin says of its library: `host.requires` on `core.native`.
//!
//! The names and the meaning of `protocol` and `needs` are frozen, because every version of heph reads
//! the manifests written for every other version. heph ignores any other key, so a later version can
//! add one and earlier versions still read the manifest. The library's own hello decides in the end.

use crate::agree::{Hello, NoConnection, Offer, PluginId, Refused, is_feature_name};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// `{"protocol": [1, 14], "needs": ["runtime_read"]}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requires {
    /// The lowest and the highest number that the library speaks.
    pub protocol: (u32, u32),
    /// The features of heph's that the plugin cannot do without. Left out of a manifest if there
    /// are none.
    pub needs: BTreeSet<String>,
}

impl Requires {
    /// What an object in a manifest says, or `None` if it is not written as here.
    #[must_use]
    pub fn parse(object: &Map<String, Value>) -> Option<Self> {
        let number = |value: &Value| u32::try_from(value.as_u64()?).ok();
        let [min, max] = object.get("protocol")?.as_array()?.as_slice() else {
            return None;
        };
        let protocol = (number(min)?, number(max)?);
        let name = |value: &Value| {
            let name = value.as_str().filter(|name| is_feature_name(name));
            name.map(str::to_owned)
        };
        let needs = match object.get("needs") {
            Some(needs) => needs.as_array()?.iter().map(name).collect::<Option<_>>()?,
            None => BTreeSet::new(),
        };
        (protocol.0 >= 1 && protocol.0 <= protocol.1).then_some(Self { protocol, needs })
    }

    /// What the library that says `hello` requires.
    #[must_use]
    pub fn of(hello: &Hello) -> Self {
        Self {
            protocol: (hello.min, hello.max),
            needs: hello.needs.iter().cloned().collect(),
        }
    }

    /// The object that [`Requires::parse`] reads.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "protocol".to_owned(),
            [self.protocol.0, self.protocol.1].into(),
        );
        if !self.needs.is_empty() {
            let needs = self.needs.iter().cloned().collect::<Vec<_>>();
            object.insert("needs".to_owned(), needs.into());
        }
        Value::Object(object)
    }

    /// Whether this heph has it all, as far as that shows before the library is there.
    pub fn check(&self, offer: &Offer<'_>) -> Result<(), Box<NoConnection>> {
        offer.check_manifest(self.protocol)?;
        let full = offer.full;
        // Assume a library that gives every number the same meaning as heph, and has all that heph
        // needs: only the library itself can say otherwise. One number above heph's own is enough to
        // stand for all of them.
        let min = self.protocol.0.max(full.min);
        let max = self.protocol.1.min(full.max.saturating_add(1));
        let digests = (min..=max).flat_map(|n| full.digest(n).copied().unwrap_or_default());
        let hello = Hello {
            min,
            max,
            digests: digests.collect(),
            provides: full.needs.clone(),
            needs: self.needs.iter().cloned().collect(),
            software: String::new(),
            refusal: String::new(),
        };
        offer.settle(&hello).map(drop)
    }

    /// Whether the library that says `hello` is the one that the manifest describes.
    pub fn check_library(&self, id: &PluginId, hello: &Hello) -> Result<(), Refused> {
        let library = Self::of(hello);
        if library.protocol != self.protocol {
            return Err(id.manifest_mismatch(self.protocol, library.protocol));
        }
        let differ: Vec<&str> = self
            .needs
            .symmetric_difference(&library.needs)
            .map(String::as_str)
            .collect();
        if !differ.is_empty() {
            return Err(id.manifest_needs_mismatch(&differ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agree::Switches;
    use crate::link::Link;
    use crate::protocol::{PluginProtocol, features, heph_hello};
    use crate::session::Protocol as _;
    use serde_json::json;

    fn parse(value: &Value) -> Option<Requires> {
        Requires::parse(value.as_object()?)
    }

    fn requires(protocol: (u32, u32), needs: &[&str]) -> Requires {
        let needs = needs.iter().map(|need| (*need).to_owned()).collect();
        Requires { protocol, needs }
    }

    #[test]
    fn what_is_written_is_what_is_read() {
        for (requires, written) in [
            (requires((1, 1), &[]), json!({"protocol": [1, 1]})),
            (
                requires((2, 14), &["runtime_read", "a.b"]),
                json!({"protocol": [2, 14], "needs": ["a.b", "runtime_read"]}),
            ),
        ] {
            assert_eq!(requires.to_json(), written);
            assert_eq!(parse(&written), Some(requires));
        }
    }

    fn id() -> PluginId {
        PluginId {
            name: "go".to_owned(),
            version: Some("1.4.0".to_owned()),
            ..PluginId::default()
        }
    }

    /// The two keys that every heph understands.
    #[test]
    fn protocol_and_needs_are_read() {
        let read = parse(&json!({"protocol": [1, 14], "needs": ["runtime_read"]}));
        assert_eq!(read, Some(requires((1, 14), &["runtime_read"])));
        assert_eq!(
            parse(&json!({"protocol": [2, 2]})),
            Some(requires((2, 2), &[]))
        );
    }

    /// Every other key is ignored, whatever it holds.
    #[test]
    fn skips_unknown_requires_key() {
        for value in [json!(1), json!(null), json!({"needs": 1}), json!(["x"])] {
            let read = parse(&json!({"protocol": [1, 1], "later": value}));
            assert_eq!(read, Some(requires((1, 1), &[])), "{value}");
        }
    }

    #[test]
    fn what_is_not_written_so_is_nothing() {
        for wrong in [
            json!({}),
            json!({"needs": []}),
            json!({"protocol": 1}),
            json!({"protocol": [1]}),
            json!({"protocol": [1, 2, 3]}),
            json!({"protocol": [0, 1]}),
            json!({"protocol": [2, 1]}),
            json!({"protocol": [1, 1.5]}),
            json!({"protocol": [1, 4_294_967_296_u64]}),
            json!({"protocol": ["1", "2"]}),
            json!({"protocol": [1, 1], "needs": "runtime_read"}),
            json!({"protocol": [1, 1], "needs": ["Not A Name"]}),
            json!({"protocol": [1, 1], "needs": [1]}),
        ] {
            assert_eq!(parse(&wrong), None, "{wrong}");
        }
    }

    /// The message has the same words as the one that the library's hello would lead to.
    #[test]
    fn what_heph_lacks_is_said_before_the_library_is_there() {
        let max = heph_hello("heph").expect("a hello").max;
        let of_heph = heph_hello("heph").expect("a hello").provides.remove(0);
        let refused = |requires: Requires| {
            let full = heph_hello("heph").expect("a hello");
            let offer = Offer {
                full: &full,
                features: features::ALL,
                switches: &Switches::default(),
                over: PluginProtocol::over(Link::C { layer: 1 }),
            };
            let why = requires.check(&offer).err();
            why.map(|why| id().no_connection(&why).message)
        };
        assert_eq!(refused(requires((1, max), &[])), None);
        assert_eq!(refused(requires((1, max), &[&of_heph])), None);
        // The library may speak any number of protocols above heph's.
        assert_eq!(refused(requires((1, u32::MAX), &[&of_heph])), None);
        assert_eq!(
            refused(requires((max + 1, max + 3), &[])).as_deref(),
            Some(&*format!(
                "plugin \"go\" 1.4.0 needs protocol {} or newer; this heph speaks up to {max}. \
                 Upgrade heph, or use an older release of \"go\".",
                max + 1
            ))
        );
        assert_eq!(
            refused(requires((1, max + 3), &["later.thing"])).as_deref(),
            Some(
                "plugin \"go\" 1.4.0 needs \"later.thing\", which this heph does not have. \
                 Upgrade heph, or use an older release of \"go\"."
            )
        );
    }

    #[test]
    fn a_library_is_the_one_of_its_manifest() {
        let mut hello = heph_hello("go").expect("a hello");
        (hello.min, hello.max) = (1, 9);
        hello.needs = vec!["a".to_owned(), "b".to_owned()];
        let said = |requires: Requires| {
            let why = requires.check_library(&id(), &hello).err();
            why.map(|why| why.message)
        };
        assert_eq!(said(requires((1, 9), &["b", "a"])), None);
        assert_eq!(
            said(requires((1, 12), &["a", "b"])).as_deref(),
            Some(
                "plugin \"go\" 1.4.0: its manifest says protocol 1 to 12, its library says 1 to 9. \
                 Use another release of \"go\", or report this to its author. If you build it \
                 yourself, repack it."
            )
        );
        // One that only the library needs, and one that only the manifest does.
        assert_eq!(
            said(requires((1, 9), &["a", "c"])).as_deref(),
            Some(
                "plugin \"go\" 1.4.0: its manifest and its library do not need the same of heph: \
                 they differ in \"b\", \"c\". Use another release of \"go\", or report this to its \
                 author. If you build it yourself, repack it."
            )
        );
    }
}
