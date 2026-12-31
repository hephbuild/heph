//! The model: what the schema says, with every name resolved and every default filled in.

use std::collections::{BTreeMap, BTreeSet};

/// One end of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Side {
    Heph,
    Plugin,
}

impl Side {
    /// As the digest writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Heph => "heph",
            Self::Plugin => "plugin",
        }
    }

    /// The other end.
    pub fn other(self) -> Self {
        match self {
            Self::Heph => Self::Plugin,
            Self::Plugin => Self::Heph,
        }
    }
}

/// What has a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The side as a whole.
    Connection,
    /// Each component that lists it in `create`'s reply: an ability.
    Component,
}

/// What the side that would send or call does where the feature is off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fallback {
    /// Leave the element out.
    Drop {
        /// What a receiver without it does, for the reviewer. Empty when the schema says nothing.
        old_meaning: String,
    },
    /// Answer this without crossing.
    Default {
        /// The reply as the schema has it, in protobuf JSON.
        json: String,
        /// The same as the op's reply message, fields in number order. What the digest covers.
        reply: Vec<u8>,
    },
    /// That one use fails.
    Refuse,
    /// The feature has no element; both sides keep the convention that was there before.
    Marker,
}

/// One feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feature {
    pub name: String,
    pub since: u32,
    /// The side that provides it.
    pub side: Side,
    pub scope: Scope,
    pub fallback: Fallback,
    /// What a user reads about its absence.
    pub effect: String,
    /// A relay may be unable to carry it.
    pub link: bool,
}

/// How an element came to be, as the digest says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// Part of number 1, or of a message or enum that is itself new.
    Base,
    /// Added by the feature of that name.
    Feature(String),
    /// Put in the place of a retired element, whose key this is (`TargetDef.8`).
    Replaces(String),
}

/// From when to when an element is part of the protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Life {
    /// The number that added it.
    pub since: u32,
    /// The number that retired it: live from `since` up to and not including `until`.
    pub until: Option<u32>,
    pub gate: Gate,
    /// The feature that decides whether it crosses: the gate's, or the one inherited from the
    /// element it replaces. `None`: every peer at a number where it is live has it.
    pub feature: Option<String>,
}

impl Life {
    /// Whether the element is part of protocol number `n`.
    pub fn live_at(&self, n: u32) -> bool {
        self.since <= n && self.until.is_none_or(|until| n < until)
    }
}

/// A field's type, without `repeated`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    /// A proto scalar, by its proto name: `string`, `uint32`, …
    Scalar(&'static str),
    Message(String),
    Enum(String),
    /// A `uint32`, the position in the payload's references of an object of this name.
    /// `component` stands for the object of whichever component the message describes.
    Ref(String),
    /// Keys are scalars.
    Map(&'static str, Box<Type>),
}

impl Type {
    /// The message a value of this type holds, a map's value included.
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Message(name) => Some(name),
            Self::Map(_, value) => value.message(),
            Self::Scalar(_) | Self::Enum(_) | Self::Ref(_) => None,
        }
    }

    /// The enum a value of this type holds, a map's value included.
    pub fn enumeration(&self) -> Option<&str> {
        match self {
            Self::Enum(name) => Some(name),
            Self::Map(_, value) => value.enumeration(),
            Self::Scalar(_) | Self::Message(_) | Self::Ref(_) => None,
        }
    }

    /// The object that a value of this type names a reference to, a map's value included.
    pub fn reference(&self) -> Option<&str> {
        match self {
            Self::Ref(name) => Some(name),
            Self::Map(_, value) => value.reference(),
            Self::Scalar(_) | Self::Message(_) | Self::Enum(_) => None,
        }
    }
}

impl std::fmt::Display for Type {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scalar(name) => f.write_str(name),
            Self::Message(name) => write!(f, "message:{name}"),
            Self::Enum(name) => write!(f, "enum:{name}"),
            Self::Ref(name) => write!(f, "ref:{name}"),
            Self::Map(key, value) => write!(f, "{key},{value}"),
        }
    }
}

/// How often a field is there. Every singular field has explicit presence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Label {
    Optional,
    Repeated,
    Map,
    /// An arm of the oneof of this name.
    Oneof(String),
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Optional => f.write_str("optional"),
            Self::Repeated => f.write_str("repeated"),
            Self::Map => f.write_str("map"),
            Self::Oneof(name) => write!(f, "oneof:{name}"),
        }
    }
}

/// One field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub number: u32,
    pub name: String,
    pub ty: Type,
    pub label: Label,
    pub life: Life,
    /// The field is the path of a records file; this is the message of its records.
    pub records: Option<String>,
    /// It may hold a secret: debug output says that it is there and how long it is, never what is in
    /// it. For a map, debug output shows the keys. For a message, it shows only that the message is
    /// there. Not in the digest.
    pub secret: bool,
}

/// One message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Without the package, nested ones with dots.
    pub name: String,
    /// The number it arrived with: that of the first element or op that carries it.
    pub since: u32,
    /// It has a oneof, and no arm is legal. In every other message a missing arm fails the call.
    pub unset: bool,
    /// Its handlers read a borrowed view. So do those of every message inside it.
    pub view: bool,
    /// It is a record of a file.
    pub file: bool,
    /// It is what the C layer's `cancel` carries: see [`Protocol::cancel`].
    pub cancel: bool,
    /// By number, retired ones included.
    pub fields: Vec<Field>,
}

impl Message {
    pub fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// Its oneofs' names, in the order of their first arms.
    pub fn oneofs(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for field in &self.fields {
            if let Label::Oneof(name) = &field.label
                && !out.contains(&name.as_str())
            {
                out.push(name);
            }
        }
        out
    }
}

/// One value of an enum. Enums are open: a receiver sees a number it does not know, and refuses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumValue {
    pub number: i32,
    /// As in the schema, with the enum's prefix.
    pub name: String,
    pub life: Life,
}

/// One enum. Its value 0 is named `…_UNSPECIFIED`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enum {
    pub name: String,
    pub since: u32,
    pub values: Vec<EnumValue>,
}

/// Something ops are sent to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub name: String,
    /// Who serves it. Ops on it go the other way from its references.
    pub exported_by: Side,
    /// The feature of the kind of component it belongs to; `None` for the two roots and for what
    /// heph exports.
    pub kind: Option<String>,
    /// It is the component itself, one of `create`'s reply.
    pub component: bool,
    /// The comment above it in the schema. Not in the digest.
    pub doc: String,
}

/// How an op is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Call,
    Start,
    OneWay,
}

impl OpKind {
    /// As the digest writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Start => "start",
            Self::OneWay => "oneway",
        }
    }
}

/// What an op's request or reply is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    Message(String),
    /// The bytes themselves, with no message around them. No converter ever applies.
    Raw,
    /// Empty.
    None,
}

impl Payload {
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Message(name) => Some(name),
            Self::Raw | Self::None => None,
        }
    }
}

impl std::fmt::Display for Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Message(name) => name,
            Self::Raw => "raw",
            Self::None => "none",
        })
    }
}

/// One op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Op {
    pub id: u32,
    /// The object it is sent to. Who receives it is that object's `exported_by`.
    pub object: String,
    /// In snake case, without the object.
    pub name: String,
    pub to: Side,
    pub kind: OpKind,
    pub request: Payload,
    pub reply: Payload,
    pub life: Life,
    /// The comment above it in the schema. Not in the digest.
    pub doc: String,
}

impl Op {
    /// `driver.parse`.
    pub fn full_name(&self) -> String {
        format!("{}.{}", self.object, self.name)
    }
}

/// The whole protocol, every element ever merged included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Protocol {
    /// The highest number the schema mentions.
    pub top: u32,
    pub features: BTreeMap<String, Feature>,
    pub messages: BTreeMap<String, Message>,
    pub enums: BTreeMap<String, Enum>,
    pub objects: BTreeMap<String, Object>,
    /// By id.
    pub ops: BTreeMap<u32, Op>,
    /// Ids below the highest one that stand for nothing.
    pub unused_ops: Vec<u32>,
}

impl Protocol {
    /// Whether the feature is a kind of component: some object is that component.
    pub fn is_kind(&self, feature: &str) -> bool {
        self.objects
            .values()
            .any(|o| o.component && o.kind.as_deref() == Some(feature))
    }

    /// What the C layer's `cancel` carries. A schema that passed `check::schema` has exactly one.
    /// No op has it as a request or a reply.
    pub fn cancel(&self) -> Option<&Message> {
        self.messages.values().find(|m| m.cancel)
    }

    /// The op that this one took over from: the one of its object that the same number retired. The
    /// checks of the schema leave no second one.
    pub fn replaced(&self, op: &Op) -> Option<&Op> {
        let is_new = matches!(op.life.gate, Gate::Replaces(_));
        let mut ops = self.ops.values().filter(|_| is_new);
        ops.find(|old| old.object == op.object && old.life.until == Some(op.life.since))
    }

    /// The number that took the op away with nothing in its place: an older peer still calls it, and
    /// only a converter answers.
    pub fn removed(&self, op: &Op) -> Option<u32> {
        let until = op.life.until?;
        let mut ops = self.ops.values().filter(|new| new.object == op.object);
        let is_replaced =
            ops.any(|new| new.life.since == until && matches!(new.life.gate, Gate::Replaces(_)));
        (!is_replaced).then_some(until)
    }

    /// The ops that took over from one another, the oldest first, and `op` as the last.
    pub fn line<'a>(&'a self, op: &'a Op) -> Vec<&'a Op> {
        let mut line: Vec<&Op> = std::iter::successors(Some(op), |op| self.replaced(op)).collect();
        line.reverse();
        line
    }

    /// What the component `object` can opt into, sorted by name: the abilities with an op on it, a
    /// retired one included, since an old plugin still lists it.
    pub fn abilities(&self, object: &str) -> Vec<&Feature> {
        let has_op = |feature: &&Feature| {
            let mut ops = self.ops.values().filter(|op| op.object == object);
            ops.any(|op| op.life.feature.as_ref() == Some(&feature.name))
        };
        let abilities = self
            .features
            .values()
            .filter(|f| f.scope == Scope::Component);
        abilities.filter(has_op).collect()
    }

    /// Every message a value of `root` can hold, `root` included.
    pub fn reach(&self, root: &str) -> BTreeSet<String> {
        self.reach_through(root, |_| true)
    }

    /// [`reach`](Self::reach), through these fields alone.
    pub fn reach_through(&self, root: &str, through: impl Fn(&Field) -> bool) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![root.to_owned()];
        while let Some(name) = todo.pop() {
            let Some(message) = self.messages.get(&name) else {
                continue;
            };
            if seen.insert(name) {
                let fields = message.fields.iter().filter(|f| through(f));
                todo.extend(fields.filter_map(|f| f.ty.message().map(str::to_owned)));
            }
        }
        seen
    }

    /// Whether a value of `root` can name a reference, in one of these fields.
    pub fn names_references(&self, root: &str, through: impl Fn(&Field) -> bool) -> bool {
        let reach = self.reach_through(root, &through);
        let messages = reach.iter().filter_map(|name| self.messages.get(name));
        let mut fields = messages.flat_map(|m| &m.fields);
        fields.any(|f| through(f) && f.ty.reference().is_some())
    }
}
