//! Messages with every field set, written byte by byte from the schema's model. No generated code
//! takes part, so a bug in the generated code cannot hide in them.

use plugin_abi::codec::What;
use protogen::Protocol;
use protogen::model::{Field, Label, Message, Type};
use std::collections::{BTreeMap, BTreeSet};

/// Every secret string and every secret `bytes` value contains this, and nothing else does.
pub const LEAK: &str = "hunter2";
/// The value of every secret number.
pub const LEAKED_NUMBER: u32 = 48_151_623;

/// The number of a field that no message has.
pub const UNKNOWN_FIELD: u32 = 536_870_908;
/// A value that no enum has.
const UNKNOWN_VALUE: u16 = 9999;

/// How many levels of nested messages have every field set. A message below that has its plain
/// fields, and a message only where a oneof has no arm without one.
const DEPTH: usize = 2;

pub struct Full {
    pub bytes: Vec<u8>,
    /// How many references it names. They are numbered 0, 1, 2, ….
    pub references: usize,
    /// How often its debug output must say `[secret`.
    pub secrets: usize,
}

/// Counts over one message and all messages inside it.
#[derive(Default)]
struct Counts {
    references: u32,
    secrets: usize,
    values: u32,
}

/// Which variant of a message to write, and the position in it.
#[derive(Clone, Copy)]
struct Place {
    /// The index of the arm to take in each oneof, and of the value in each enum. It wraps around.
    variant: usize,
    /// How many more levels of nested messages have every field set.
    depth: usize,
    /// A field around this position is secret.
    hidden: bool,
}

pub struct Maker {
    protocol: Protocol,
    /// For each message, the least depth of messages that must lie inside it.
    least: BTreeMap<String, usize>,
    /// What [`Self::all`] has set so far: `Def.colour`, and `Def.colour: Colour.RED`.
    set: BTreeSet<String>,
}

impl Maker {
    pub fn new(protocol: Protocol) -> Self {
        let mut least = BTreeMap::new();
        // Repeat until nothing changes: a oneof whose arms hold the message itself takes more than
        // one round.
        loop {
            let of = |m: &Message| Some((m.name.clone(), least_inside(m, protocol.top, &least)?));
            let next: BTreeMap<_, _> = protocol.messages.values().filter_map(of).collect();
            if next == least {
                break;
            }
            least = next;
        }
        assert_eq!(least.len(), protocol.messages.len());
        Self {
            protocol,
            least,
            set: BTreeSet::new(),
        }
    }

    /// Enough messages to see each arm and each enum value of `name` once.
    pub fn all(&mut self, name: &str) -> Vec<Full> {
        let message = self.message(name).clone();
        let needs = |field: &Field| {
            let values = field.ty.enumeration().map(|name| self.values(name).len());
            self.beside(&message, field).len() * values.unwrap_or(1)
        };
        let variants = self.live(&message).map(needs).max().unwrap_or(1);
        let one = |variant| {
            let mut counts = Counts::default();
            let place = Place {
                variant,
                depth: DEPTH,
                hidden: false,
            };
            let bytes = self.write(&message, place, &mut counts);
            Full {
                bytes,
                references: counts.references as usize,
                secrets: counts.secrets,
            }
        };
        let all = (0..variants).map(one).collect();
        for variant in 0..variants {
            self.note(&message, variant);
        }
        all
    }

    /// Bytes to append to a message `name`, each with something that no number has: an unknown field,
    /// and an unknown value for each of its enum fields. Each case also has the place and the kind of
    /// error that the reader must report.
    pub fn unknown(&self, name: &str) -> Vec<(String, What, Vec<u8>)> {
        let mut field = Vec::new();
        Value::Number(1).write(UNKNOWN_FIELD, &mut field);
        let mut all = vec![(name.to_owned(), What::UnknownField(UNKNOWN_FIELD), field)];
        let message = self.message(name);
        for field in self.live(message).filter(|f| f.ty.enumeration().is_some()) {
            let at = format!("{name}.{}", field.name);
            let mut value = Vec::new();
            match field.label {
                Label::Map => {
                    Value::Bytes(b"other".to_vec()).write(1, &mut value);
                    Value::Number(UNKNOWN_VALUE.into()).write(2, &mut value);
                }
                _ => varint(UNKNOWN_VALUE.into(), &mut value),
            }
            let value = match field.label {
                Label::Map | Label::Repeated => Value::Bytes(value),
                Label::Optional | Label::Oneof(_) => Value::Number(UNKNOWN_VALUE.into()),
            };
            let mut bytes = Vec::new();
            value.write(field.number, &mut bytes);
            all.push((at, What::UnknownValue(UNKNOWN_VALUE.into()), bytes));
        }
        all
    }

    /// Every enum field that the newest number has, as `Def.colour`.
    pub fn enum_fields(&self) -> BTreeSet<String> {
        let fields = self.protocol.messages.values().flat_map(|message| {
            let enums = self.live(message).filter(|f| f.ty.enumeration().is_some());
            enums.map(|field| format!("{}.{}", message.name, field.name))
        });
        fields.collect()
    }

    /// The field `number` of a message, if it has been the same at every number so far.
    pub fn at_every_number(&self, message: &str, number: u32) -> Option<&Field> {
        let mut fields = self.message(message).fields.iter();
        let field = fields.find(|f| f.number == number)?;
        let live = (1..=self.number()).all(|n| field.life.live_at(n));
        (live && field.life.feature.is_none()).then_some(field)
    }

    /// The fields and enum values that were in no message of [`Self::all`] so far.
    pub fn never_set(&self) -> Vec<String> {
        let mut every = BTreeSet::new();
        for message in self.protocol.messages.values() {
            for field in self.live(message) {
                let at = format!("{}.{}", message.name, field.name);
                if let Some(name) = field.ty.enumeration() {
                    let values = self.values(name).into_iter();
                    every.extend(values.map(|(_, value)| format!("{at}: {value}")));
                }
                every.insert(at);
            }
        }
        every.difference(&self.set).cloned().collect()
    }

    /// The newest number, whose messages these are.
    pub fn number(&self) -> u32 {
        self.protocol.top
    }

    pub fn names(&self) -> BTreeSet<&str> {
        self.protocol.messages.keys().map(String::as_str).collect()
    }

    fn note(&mut self, message: &Message, variant: usize) {
        let mut set = Vec::new();
        for field in self.live(message) {
            let Some(variant) = self.chosen(message, field, variant) else {
                continue;
            };
            let at = format!("{}.{}", message.name, field.name);
            if let Some(name) = field.ty.enumeration() {
                set.push(format!("{at}: {}", self.enum_value(name, variant).1));
            }
            set.push(at);
        }
        self.set.extend(set);
    }

    fn message(&self, name: &str) -> &Message {
        &self.protocol.messages[name]
    }

    /// The fields that the newest number has.
    fn live<'a>(&'a self, message: &'a Message) -> impl Iterator<Item = &'a Field> {
        let top = self.protocol.top;
        message.fields.iter().filter(move |f| f.life.live_at(top))
    }

    fn arms<'a>(&'a self, message: &'a Message, oneof: &str) -> Vec<&'a Field> {
        let is_arm = |f: &&Field| matches!(&f.label, Label::Oneof(name) if name == oneof);
        self.live(message).filter(is_arm).collect()
    }

    /// The enum's values with their full names. 0 is one of them, because it is a valid value.
    fn values(&self, name: &str) -> Vec<(i32, String)> {
        let values = self.protocol.enums[name].values.iter();
        let live = values.filter(|v| v.life.live_at(self.protocol.top));
        live.map(|v| (v.number, format!("{name}.{}", v.name)))
            .collect()
    }

    fn enum_value(&self, name: &str, variant: usize) -> (i32, String) {
        let values = self.values(name);
        values[variant % values.len()].clone()
    }

    /// The arms of the field's oneof, or the field alone.
    fn beside<'a>(&'a self, message: &'a Message, field: &'a Field) -> Vec<&'a Field> {
        match &field.label {
            Label::Oneof(oneof) => self.arms(message, oneof),
            _ => vec![field],
        }
    }

    /// Which variant of its value the field has, or `None` if this variant of the message does not
    /// set it. A variant sets every field, but only one arm of each oneof.
    fn chosen(&self, message: &Message, field: &Field, variant: usize) -> Option<usize> {
        let beside = self.beside(message, field);
        if beside[variant % beside.len()].number != field.number {
            return None;
        }
        // An arm gets its next enum value after every arm was set once.
        Some(match field.ty.enumeration() {
            Some(_) => variant / beside.len(),
            None => variant,
        })
    }

    /// Whether the field is set at the lowest level, where a nested message is left out if possible.
    fn needed(&self, message: &Message, field: &Field) -> bool {
        let Label::Oneof(oneof) = &field.label else {
            return field.ty.message().is_none();
        };
        let arms = self.arms(message, oneof);
        let inside = |f: &&Field| f.ty.message().map_or(0, |name| 1 + self.least[name]);
        let smallest = arms.into_iter().min_by_key(inside);
        smallest.is_some_and(|arm| arm.number == field.number)
            && !(message.unset && field.ty.message().is_some())
    }

    fn write(&self, message: &Message, place: Place, counts: &mut Counts) -> Vec<u8> {
        let mut out = Vec::new();
        for field in self.live(message) {
            let variant = match place.depth {
                0 => self.needed(message, field).then_some(place.variant),
                _ => self.chosen(message, field, place.variant),
            };
            if let Some(variant) = variant {
                self.field(field, Place { variant, ..place }, counts, &mut out);
            }
        }
        out
    }

    fn field(&self, field: &Field, place: Place, counts: &mut Counts, out: &mut Vec<u8>) {
        let hidden = place.hidden || field.secret;
        let times = match field.label {
            Label::Repeated | Label::Map => 2,
            Label::Optional | Label::Oneof(_) => 1,
        };
        if field.secret && !place.hidden {
            counts.secrets += times;
        }
        let mut packed = Vec::new();
        for i in 0..times {
            let inside = Place {
                variant: place.variant + i,
                hidden,
                ..place
            };
            if let Type::Map(key, value) = &field.ty {
                assert_eq!(*key, "string", "teach this test keys of another type");
                // The keys of a secret map are shown, unless something around it is secret.
                let key = if place.hidden { LEAK } else { "key" };
                let mut entry = Vec::new();
                Value::Bytes(format!("{key}{i}").into_bytes()).write(1, &mut entry);
                self.value(value, inside, counts).write(2, &mut entry);
                Value::Bytes(entry).write(field.number, out);
                continue;
            }
            match self.value(&field.ty, inside, counts) {
                Value::Number(number) if field.label == Label::Repeated => {
                    varint(number, &mut packed);
                }
                value => value.write(field.number, out),
            }
        }
        if !packed.is_empty() {
            Value::Bytes(packed).write(field.number, out);
        }
    }

    /// One value of a type that is not a map.
    fn value(&self, ty: &Type, place: Place, counts: &mut Counts) -> Value {
        counts.values += 1;
        let number = match place.hidden {
            true => LEAKED_NUMBER,
            false => counts.values,
        };
        match ty {
            Type::Scalar("string" | "bytes") => {
                let text = if place.hidden { LEAK } else { "open" };
                Value::Bytes(format!("{text}{number}").into_bytes())
            }
            Type::Scalar("bool") => Value::Number(1),
            Type::Scalar("int32" | "int64" | "uint32" | "uint64") => {
                Value::Number(u64::from(number))
            }
            Type::Scalar("double") => Value::Double(f64::from(number)),
            Type::Enum(name) => {
                // A negative value takes ten bytes, as in every protobuf library.
                let (number, _) = self.enum_value(name, place.variant);
                Value::Number(i64::from(number).cast_unsigned())
            }
            Type::Ref(_) => {
                counts.references += 1;
                Value::Number(u64::from(counts.references - 1))
            }
            Type::Message(name) => {
                let place = Place {
                    depth: place.depth.saturating_sub(1),
                    ..place
                };
                Value::Bytes(self.write(self.message(name), place, counts))
            }
            Type::Scalar(_) | Type::Map(..) => panic!("teach this test values of type {ty}"),
        }
    }
}

/// What a value is on the wire.
enum Value {
    Number(u64),
    Double(f64),
    Bytes(Vec<u8>),
}

impl Value {
    fn write(&self, field: u32, out: &mut Vec<u8>) {
        let tag = |wire_type: u32| u64::from(field << 3 | wire_type);
        match self {
            Self::Number(number) => {
                varint(tag(0), out);
                varint(*number, out);
            }
            Self::Double(number) => {
                varint(tag(1), out);
                out.extend(number.to_le_bytes());
            }
            Self::Bytes(bytes) => {
                varint(tag(2), out);
                varint(bytes.len() as u64, out);
                out.extend(bytes);
            }
        }
    }
}

fn varint(mut number: u64, out: &mut Vec<u8>) {
    while number > 0x7f {
        out.push((number & 0x7f) as u8 | 0x80);
        number >>= 7;
    }
    out.push(number as u8);
}

/// The value of `Maker::least` for one message. `None` if a oneof has no arm whose message is in
/// `least` yet.
fn least_inside(message: &Message, top: u32, least: &BTreeMap<String, usize>) -> Option<usize> {
    let mut most = 0;
    if message.unset {
        return Some(most);
    }
    for oneof in message.oneofs() {
        let is_arm = |f: &&Field| matches!(&f.label, Label::Oneof(name) if name == oneof);
        let arms = message.fields.iter().filter(is_arm);
        let inside = |arm: &Field| match arm.ty.message() {
            None => Some(0),
            Some(name) => Some(1 + least.get(name)?),
        };
        let live = arms.filter(|f| f.life.live_at(top));
        most = most.max(live.filter_map(inside).min()?);
    }
    Some(most)
}
