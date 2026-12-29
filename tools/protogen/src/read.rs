//! Descriptors to model. Refuses what one element says wrongly; `check` has the rules that need
//! the whole schema.

use crate::Problems;
use crate::model::{
    Enum, EnumValue, Fallback, Feature, Field, Gate, Label, Life, Message, Object, Op, OpKind,
    Payload, Protocol, Scope, Side, Type,
};
use buffa::editions::{EnumType, FieldPresence};
use buffa_descriptor::reflect::{DynamicMessage, Value};
use buffa_descriptor::{
    DescriptorPool, EnumDescriptor, FieldKind, MessageDescriptor, ScalarType, SingularKind,
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The package of the annotations.
const OPTIONS: &str = "heph";

/// What an element's annotation says about when it came and went.
#[derive(Default, Clone)]
struct Raw {
    feature: Option<String>,
    since: Option<u32>,
    until: Option<u32>,
}

/// One message's or element's options, read through the pool.
struct Options {
    pool: Arc<DescriptorPool>,
    set: Option<DynamicMessage>,
}

impl Options {
    fn new<O>(pool: &Arc<DescriptorPool>, options: Option<&O>) -> Self
    where
        O: buffa::Message + buffa::MessageName,
    {
        Self {
            pool: Arc::clone(pool),
            set: options.and_then(|o| DynamicMessage::from_options(Arc::clone(pool), o)),
        }
    }

    fn get(&self, name: &str) -> Option<&Value> {
        let ext = self.pool.extension_by_name(&format!("{OPTIONS}.{name}"))?;
        self.set.as_ref()?.field_by_number(ext.field().number())
    }

    fn text(&self, name: &str) -> Option<String> {
        text(self.get(name))
    }

    fn number(&self, name: &str) -> Option<u32> {
        number(self.get(name))
    }

    fn flag(&self, name: &str) -> bool {
        matches!(self.get(name), Some(Value::Bool(true)))
    }

    fn life(&self, prefix: &str) -> Raw {
        Raw {
            feature: self.text(&format!("{prefix}feature")),
            since: self.number(&format!("{prefix}since")),
            until: self.number(&format!("{prefix}until")),
        }
    }
}

fn text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn number(value: Option<&Value>) -> Option<u32> {
    match value {
        Some(Value::U32(n)) => Some(*n),
        _ => None,
    }
}

/// A field of an annotation's message, by name.
fn part<'a>(pool: &DescriptorPool, message: &'a DynamicMessage, name: &str) -> Option<&'a Value> {
    let field = pool.message(message.message_index()).field_by_name(name)?;
    message.field_by_number(field.number())
}

fn side(value: Option<&Value>) -> Option<Side> {
    match value {
        Some(Value::EnumNumber(1)) => Some(Side::Heph),
        Some(Value::EnumNumber(2)) => Some(Side::Plugin),
        _ => None,
    }
}

fn scalar(ty: ScalarType) -> &'static str {
    match ty {
        ScalarType::Double => "double",
        ScalarType::Float => "float",
        ScalarType::Int32 => "int32",
        ScalarType::Int64 => "int64",
        ScalarType::Uint32 => "uint32",
        ScalarType::Uint64 => "uint64",
        ScalarType::Sint32 => "sint32",
        ScalarType::Sint64 => "sint64",
        ScalarType::Fixed32 => "fixed32",
        ScalarType::Fixed64 => "fixed64",
        ScalarType::Sfixed32 => "sfixed32",
        ScalarType::Sfixed64 => "sfixed64",
        ScalarType::Bool => "bool",
        ScalarType::String => "string",
        ScalarType::Bytes => "bytes",
    }
}

/// `ApplyTransitive` as `apply_transitive`.
fn snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// The comments above services and their methods, by full name.
fn service_docs(pool: &DescriptorPool) -> BTreeMap<String, String> {
    // The field numbers of `descriptor.proto` that make up the path to one.
    const SERVICES: i32 = 6;
    const METHODS: i32 = 2;
    let at = |i: &i32| usize::try_from(*i).ok();
    let mut docs = BTreeMap::new();
    for file in pool.files() {
        let locations = file.source_code_info.as_option().map(|info| &info.location);
        for location in locations.into_iter().flatten() {
            let (service, method) = match location.path.as_slice() {
                [SERVICES, service] => (service, None),
                [SERVICES, service, METHODS, method] => (service, Some(method)),
                _ => continue,
            };
            let Some(text) = location.leading_comments.as_deref() else {
                continue;
            };
            let Some(service) = at(service).and_then(|i| file.service.get(i)) else {
                continue;
            };
            let method = method.and_then(at).and_then(|i| service.method.get(i));
            let method = method.map(|method| method.name.as_deref());
            let name = [file.package.as_deref(), service.name.as_deref()]
                .into_iter()
                .chain(method)
                .flatten()
                .collect::<Vec<_>>()
                .join(".");
            let lines = text
                .lines()
                .map(|line| line.strip_prefix(' ').unwrap_or(line));
            docs.insert(name, lines.collect::<Vec<_>>().join("\n"));
        }
    }
    docs
}

/// A feature's name, as the hello's rules want it.
pub(crate) fn valid_feature_name(name: &str) -> bool {
    name.len() <= 64
        && name.split('.').all(|word| {
            word.starts_with(|c: char| c.is_ascii_lowercase())
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}

struct Reader {
    pool: Arc<DescriptorPool>,
    package: String,
    problems: Problems,
    features: BTreeMap<String, Feature>,
}

impl Reader {
    fn local(&self, full: &str) -> Option<String> {
        full.strip_prefix(&self.package)?
            .strip_prefix('.')
            .map(str::to_owned)
    }

    /// The local name of a type a field uses. One of another package would be outside the digest.
    fn used(&mut self, at: &str, full: &str) -> String {
        self.local(full).unwrap_or_else(|| {
            self.problems.add(
                at,
                format_args!(
                    "`{full}` is not of the package `{}`, so no digest covers it",
                    self.package
                ),
            );
            full.to_owned()
        })
    }

    fn feature(&mut self, set: &DynamicMessage) {
        let pool = Arc::clone(&self.pool);
        let get = |name| part(&pool, set, name);
        let name = text(get("name")).unwrap_or_default();
        let at = format!("feature {name}");
        if !valid_feature_name(&name) {
            self.problems.add(
                &at,
                "a name is at most 64 bytes of `[a-z][a-z0-9_]*(\\.[a-z][a-z0-9_]*)*`",
            );
        }
        let since = number(get("since")).unwrap_or(0);
        if since == 0 {
            self.problems
                .add(&at, "has no `since`, the number that adds it");
        }
        let Some(side) = side(get("side")) else {
            self.problems
                .add(&at, "has no `side`: which end provides it?");
            return;
        };
        let scope = match get("scope") {
            Some(Value::EnumNumber(2)) => Scope::Component,
            _ => Scope::Connection,
        };
        let effect = text(get("effect")).unwrap_or_default();
        if effect.trim().is_empty() {
            self.problems
                .add(&at, "has no `effect`: what does a user lose without it?");
        }
        let fallback = match get("absent") {
            Some(Value::Message(absent)) => {
                let arm = |name| match part(&pool, absent, name) {
                    Some(Value::Message(arm)) => Some(arm),
                    _ => None,
                };
                if let Some(drop) = arm("drop") {
                    Some(Fallback::Drop {
                        old_meaning: text(part(&pool, drop, "old_meaning")).unwrap_or_default(),
                    })
                } else if let Some(default) = arm("default") {
                    let json = text(part(&pool, default, "reply")).unwrap_or_default();
                    // Its bytes need the op, which is read later.
                    Some(Fallback::Default {
                        json,
                        reply: Vec::new(),
                    })
                } else if arm("refuse").is_some() {
                    Some(Fallback::Refuse)
                } else {
                    arm("marker").map(|_| Fallback::Marker)
                }
            }
            _ => None,
        };
        let Some(fallback) = fallback else {
            self.problems.add(
                &at,
                "has no `absent`: what happens where the other side lacks it?",
            );
            return;
        };
        let link = matches!(get("link"), Some(Value::Bool(true)));
        let feature = Feature {
            name: name.clone(),
            since,
            side,
            scope,
            fallback,
            effect,
            link,
        };
        if self.features.insert(name, feature).is_some() {
            self.problems.add(&at, "is declared twice");
        }
    }

    /// The number an element's own annotation gives it; `None`: it arrives with its container.
    fn own_number(&mut self, at: &str, raw: &Raw) -> Option<u32> {
        match (&raw.feature, raw.since) {
            (Some(_), Some(_)) => {
                self.problems.add(at, "has both a feature and `since`; a feature says when it was added, and a reshape inherits its feature");
                raw.since
            }
            (Some(name), None) => match self.features.get(name) {
                Some(feature) => Some(feature.since),
                None => {
                    self.problems
                        .add(at, format_args!("no feature is called `{name}`"));
                    None
                }
            },
            (None, since) => since,
        }
    }

    /// The lives of one container's elements, `(key, annotation)` each. `kind` and `container` are
    /// for messages, `arrived` is the container's own number.
    fn lives(
        &mut self,
        kind: &str,
        container: &str,
        arrived: u32,
        raws: &[(String, Raw)],
    ) -> Vec<Life> {
        let numbers: Vec<u32> = raws
            .iter()
            .map(|(key, raw)| {
                let at = format!("{kind} {key}");
                let own = self.own_number(&at, raw).unwrap_or(arrived);
                if own < arrived {
                    self.problems.add(
                        &at,
                        format_args!("is of number {own}, but {container} arrived with {arrived}"),
                    );
                }
                if raw.until.is_some_and(|until| until <= own) {
                    self.problems.add(
                        &at,
                        format_args!(
                            "is retired by the number that adds it, {own}, or by an older one"
                        ),
                    );
                }
                own
            })
            .collect();
        // Oldest first, since what a reshape inherits may itself be inherited.
        let mut order: Vec<usize> = (0..raws.len()).collect();
        order.sort_by_key(|i| numbers.get(*i).copied());
        let mut out: Vec<Option<Life>> = vec![None; raws.len()];
        for i in order {
            let (Some((key, raw)), Some(since)) = (raws.get(i), numbers.get(i).copied()) else {
                continue;
            };
            let at = format!("{kind} {key}");
            let (gate, feature) = if let Some(reshape) = raw.since.filter(|_| raw.feature.is_none())
            {
                let retired: Vec<(&str, Option<String>)> = raws
                    .iter()
                    .zip(&out)
                    .filter(|((_, other), _)| other.until == Some(reshape))
                    .map(|((key, _), life)| {
                        (key.as_str(), life.as_ref().and_then(|l| l.feature.clone()))
                    })
                    .collect();
                match retired.split_first() {
                    None => {
                        self.problems.add(&at, format_args!(
                            "has `since` {reshape}, but nothing beside it in {container} is retired by {reshape}: it is an addition, which needs a feature of its own"
                        ));
                        (Gate::Base, None)
                    }
                    Some(((first, feature), rest)) => {
                        if rest.iter().any(|(_, other)| other != feature) {
                            self.problems.add(&at, format_args!(
                                "stands beside elements of two features that {reshape} retires, so it could inherit either; it is an addition, which needs a feature of its own"
                            ));
                        }
                        (Gate::Replaces((*first).to_owned()), feature.clone())
                    }
                }
            } else if let Some(name) = &raw.feature {
                (Gate::Feature(name.clone()), Some(name.clone()))
            } else {
                (Gate::Base, None)
            };
            if let Some(slot) = out.get_mut(i) {
                *slot = Some(Life {
                    since,
                    until: raw.until,
                    gate,
                    feature,
                });
            }
        }
        out.into_iter().flatten().collect()
    }

    fn field_type(&mut self, at: &str, kind: SingularKind, options: &Options) -> Type {
        let reference = options.text("ref");
        let pool = Arc::clone(&self.pool);
        match kind {
            SingularKind::Scalar(ScalarType::Uint32) if reference.is_some() => {
                Type::Ref(reference.unwrap_or_default())
            }
            _ if reference.is_some() => {
                self.problems
                    .add(at, "names a reference, so it has to be a `uint32`");
                Type::Ref(reference.unwrap_or_default())
            }
            SingularKind::Scalar(ty) => Type::Scalar(scalar(ty)),
            SingularKind::Enum(index) => {
                Type::Enum(self.used(at, pool.enumeration(index).full_name()))
            }
            SingularKind::Message(index) => {
                Type::Message(self.used(at, pool.message(index).full_name()))
            }
        }
    }

    fn payload(&mut self, at: &str, index: buffa_descriptor::MessageIndex) -> Payload {
        let pool = Arc::clone(&self.pool);
        let full = pool.message(index).full_name();
        match full.strip_prefix(OPTIONS).and_then(|f| f.strip_prefix('.')) {
            Some("Raw") => Payload::Raw,
            Some("None") => Payload::None,
            _ => Payload::Message(self.used(at, full)),
        }
    }
}

/// One container's elements before the numbers are known.
struct Shape<T> {
    head: T,
    raws: Vec<(String, Raw)>,
}

/// The number an element is added by, its container's being `container`.
fn added_by(features: &BTreeMap<String, Feature>, raw: &Raw, container: u32) -> u32 {
    let feature = raw.feature.as_ref().and_then(|f| features.get(f));
    raw.since.or(feature.map(|f| f.since)).unwrap_or(container)
}

/// Lowers `name`'s number to `number`; whether that changed it.
fn arrive(numbers: &mut BTreeMap<String, u32>, name: &str, number: u32) -> bool {
    match numbers.get_mut(name) {
        Some(known) if *known <= number => false,
        Some(known) => {
            *known = number;
            true
        }
        None => {
            numbers.insert(name.to_owned(), number);
            true
        }
    }
}

/// A life for an element whose real one needs every message's number.
const UNKNOWN: Life = Life {
    since: 0,
    until: None,
    gate: Gate::Base,
    feature: None,
};

impl Reader {
    fn message(&mut self, name: String, descriptor: &MessageDescriptor) -> Shape<Message> {
        let pool = Arc::clone(&self.pool);
        let options = Options::new(&pool, descriptor.options());
        let (mut fields, mut raws) = (Vec::new(), Vec::new());
        for field in descriptor.fields() {
            let key = format!("{name}.{}", field.number());
            let at = format!("field {name}.{}", field.name());
            let options = Options::new(&pool, field.options());
            let (ty, label) = match field.kind() {
                FieldKind::Singular(kind) => {
                    let oneof = field
                        .oneof_index()
                        .and_then(|i| descriptor.oneofs().get(usize::from(i)))
                        .filter(|oneof| !oneof.is_synthetic());
                    if oneof.is_none() && field.presence() != FieldPresence::Explicit {
                        self.problems.add(&at, "has no explicit presence, so a receiver cannot tell absent from its default");
                    }
                    let label =
                        oneof.map_or(Label::Optional, |o| Label::Oneof(o.name().to_owned()));
                    (self.field_type(&at, kind, &options), label)
                }
                FieldKind::List(kind) => (self.field_type(&at, kind, &options), Label::Repeated),
                FieldKind::Map { key, value } => {
                    let value = self.field_type(&at, value, &options);
                    (Type::Map(scalar(key), Box::new(value)), Label::Map)
                }
            };
            if field.is_delimited() {
                self.problems.add(
                    &at,
                    "has the delimited encoding, which the digest does not show",
                );
            }
            raws.push((key, options.life("")));
            fields.push(Field {
                number: field.number(),
                name: field.name().to_owned(),
                ty,
                label,
                life: UNKNOWN,
                records: options.text("records"),
                secret: options.flag("secret"),
            });
        }
        let head = Message {
            since: 0,
            unset: options.flag("unset"),
            view: options.flag("view"),
            file: options.flag("file"),
            cancel: options.flag("cancel"),
            fields,
            name,
        };
        Shape { head, raws }
    }

    fn enumeration(&mut self, name: String, descriptor: &EnumDescriptor) -> Shape<Enum> {
        let pool = Arc::clone(&self.pool);
        let at = format!("enum {name}");
        if descriptor.enum_type() != EnumType::Open {
            self.problems.add(
                &at,
                "is closed, so a receiver cannot see a value it does not know",
            );
        }
        let (mut values, mut raws) = (Vec::new(), Vec::new());
        for value in descriptor.values() {
            if value.number() == 0 && !value.name().ends_with("_UNSPECIFIED") {
                self.problems
                    .add(&at, "has a value 0 that is not called `…_UNSPECIFIED`");
            }
            raws.push((
                format!("{name}.{}", value.number()),
                Options::new(&pool, value.options()).life("value_"),
            ));
            values.push(EnumValue {
                number: value.number(),
                name: value.name().to_owned(),
                life: UNKNOWN,
            });
        }
        Shape {
            head: Enum {
                name,
                since: 0,
                values,
            },
            raws,
        }
    }

    /// The objects, and the ops of each.
    fn services(&mut self) -> (BTreeMap<String, Object>, Vec<Shape<Vec<Op>>>) {
        let pool = Arc::clone(&self.pool);
        let (mut objects, mut out) = (BTreeMap::new(), Vec::new());
        let mut docs = service_docs(&pool);
        for service in pool.services() {
            let Some(service_name) = self.local(service.full_name()) else {
                continue;
            };
            let options = Options::new(&pool, service.options());
            let Some(Value::Message(set)) = options.get("object") else {
                self.problems.add(
                    format_args!("service {service_name}"),
                    "has no `(heph.object)`",
                );
                continue;
            };
            let name = text(part(&pool, set, "name")).unwrap_or_default();
            let at = format!("object {name}");
            let Some(exported_by) = side(part(&pool, set, "exported_by")) else {
                self.problems.add(&at, "has no `exported_by`");
                continue;
            };
            let object = Object {
                name: name.clone(),
                exported_by,
                kind: text(part(&pool, set, "kind")).filter(|kind| !kind.is_empty()),
                component: matches!(part(&pool, set, "component"), Some(Value::Bool(true))),
                doc: docs.remove(service.full_name()).unwrap_or_default(),
            };
            if objects.insert(name.clone(), object).is_some() {
                self.problems.add(&at, "is declared twice");
            }
            let mut shape = Shape {
                head: Vec::new(),
                raws: Vec::new(),
            };
            for method in service.methods() {
                let op_name = snake(method.name());
                let at = format!("op {name}.{op_name}");
                let options = Options::new(&pool, method.options());
                let Some(Value::Message(set)) = options.get("op") else {
                    self.problems.add(&at, "has no `(heph.op)`");
                    continue;
                };
                let get = |name| part(&pool, set, name);
                let kind = match get("kind") {
                    Some(Value::EnumNumber(1)) => OpKind::Call,
                    Some(Value::EnumNumber(2)) => OpKind::Start,
                    Some(Value::EnumNumber(3)) => OpKind::OneWay,
                    _ => {
                        self.problems
                            .add(&at, "has no `kind`: is it a call, a start or one-way?");
                        continue;
                    }
                };
                if method.is_client_streaming() || method.is_server_streaming() {
                    self.problems
                        .add(&at, "streams, which the C layer has no form for");
                }
                let id = number(get("id")).unwrap_or(0);
                if id == 0 {
                    self.problems.add(&at, "has no `id`");
                }
                shape.raws.push((
                    id.to_string(),
                    Raw {
                        feature: text(get("feature")),
                        since: number(get("since")),
                        until: number(get("until")),
                    },
                ));
                shape.head.push(Op {
                    id,
                    object: name.clone(),
                    name: op_name,
                    to: exported_by,
                    kind,
                    request: self.payload(&at, method.input()),
                    reply: self.payload(&at, method.output()),
                    life: UNKNOWN,
                    doc: docs
                        .remove(&format!("{}.{}", service.full_name(), method.name()))
                        .unwrap_or_default(),
                });
            }
            out.push(shape);
        }
        (objects, out)
    }

    /// The bytes of each `default` reply. Exactly one op can have it, since the digest has one.
    fn default_replies(&mut self, ops: &BTreeMap<u32, Op>) {
        let pool = Arc::clone(&self.pool);
        let mut features = std::mem::take(&mut self.features);
        for feature in features.values_mut() {
            let Fallback::Default { json, reply } = &mut feature.fallback else {
                continue;
            };
            let at = format!("feature {}", feature.name);
            let mut of = ops
                .values()
                .filter(|op| op.life.gate == Gate::Feature(feature.name.clone()));
            let (Some(op), None) = (of.next(), of.next()) else {
                self.problems.add(
                    &at,
                    "has a `default` reply, so it has to have exactly one op, whose reply that is",
                );
                continue;
            };
            let Some(index) = op
                .reply
                .message()
                .and_then(|name| pool.message_index(&format!("{}.{name}", self.package)))
            else {
                self.problems.add(
                    &at,
                    format_args!(
                        "has a `default` reply, but `{}` replies with no message",
                        op.full_name()
                    ),
                );
                continue;
            };
            match DynamicMessage::from_json(Arc::clone(&pool), index, json) {
                Ok(message) => *reply = message.encode_to_vec(),
                Err(err) => self.problems.add(
                    &at,
                    format_args!("its `default` reply is no {}: {err}", op.reply),
                ),
            }
        }
        self.features = features;
    }
}

impl Protocol {
    /// Reads the schema of `package` from a serialized `FileDescriptorSet` that holds it and all
    /// it imports, `google/protobuf/descriptor.proto` included. Every problem found is in the
    /// error, not only the first.
    pub fn read(set: &[u8], package: &str) -> Result<Self, Problems> {
        let pool = DescriptorPool::decode(set)
            .map_err(|err| Problems(vec![format!("the descriptors do not decode: {err}")]))?;
        let pool = Arc::new(pool);
        let mut r = Reader {
            pool: Arc::clone(&pool),
            package: package.to_owned(),
            problems: Problems::default(),
            features: BTreeMap::new(),
        };

        let mut unused_ops = Vec::new();
        for file in pool
            .files()
            .iter()
            .filter(|f| f.package.as_deref() == Some(package))
        {
            let options = Options::new(&pool, file.options.as_option());
            if let Some(Value::List(features)) = options.get("declare") {
                for feature in features {
                    if let Value::Message(set) = feature {
                        r.feature(set);
                    }
                }
            }
            if let Some(Value::List(ids)) = options.get("unused_op") {
                unused_ops.extend(ids.iter().filter_map(|id| number(Some(id))));
            }
        }
        unused_ops.sort_unstable();

        let (mut messages, mut enums) = (Vec::new(), Vec::new());
        for descriptor in pool.messages() {
            // A map's entry is a message to the descriptors and to nobody else.
            if descriptor.options().and_then(|o| o.map_entry) == Some(true) {
                continue;
            }
            if let Some(name) = r.local(descriptor.full_name()) {
                messages.push(r.message(name, descriptor));
            }
        }
        for descriptor in pool.enums() {
            if let Some(name) = r.local(descriptor.full_name()) {
                enums.push(r.enumeration(name, descriptor));
            }
        }
        let (objects, services) = r.services();

        // A message or an enum arrives with the first element that carries it.
        let mut numbers: BTreeMap<String, u32> = BTreeMap::new();
        for shape in &services {
            for (op, (_, raw)) in shape.head.iter().zip(&shape.raws) {
                let number = added_by(&r.features, raw, 1);
                for name in [op.request.message(), op.reply.message()]
                    .into_iter()
                    .flatten()
                {
                    arrive(&mut numbers, name, number);
                }
            }
        }
        // The link has carried the cancel message from the start.
        for shape in messages.iter().filter(|shape| shape.head.cancel) {
            arrive(&mut numbers, &shape.head.name, 1);
        }
        let mut moved = true;
        while moved {
            moved = false;
            for shape in &messages {
                let Some(container) = numbers.get(&shape.head.name).copied() else {
                    continue;
                };
                for (field, (_, raw)) in shape.head.fields.iter().zip(&shape.raws) {
                    let number = added_by(&r.features, raw, container);
                    let used = [
                        field.ty.message(),
                        field.ty.enumeration(),
                        field.records.as_deref(),
                    ];
                    for name in used.into_iter().flatten() {
                        moved |= arrive(&mut numbers, name, number);
                    }
                }
            }
        }

        let mut protocol = Self {
            top: 1,
            features: BTreeMap::new(),
            messages: BTreeMap::new(),
            enums: BTreeMap::new(),
            objects,
            ops: BTreeMap::new(),
            unused_ops,
        };
        for Shape { mut head, raws } in messages {
            let Some(since) = numbers.get(&head.name).copied() else {
                r.problems.add(
                    format_args!("message {}", head.name),
                    "is carried by no op and no other message",
                );
                continue;
            };
            head.since = since;
            let lives = r.lives("field", &head.name, since, &raws);
            for (field, life) in head.fields.iter_mut().zip(lives) {
                field.life = life;
            }
            head.fields.sort_by_key(|f| f.number);
            protocol.messages.insert(head.name.clone(), head);
        }
        for Shape { mut head, raws } in enums {
            let Some(since) = numbers.get(&head.name).copied() else {
                r.problems.add(
                    format_args!("enum {}", head.name),
                    "is carried by no message",
                );
                continue;
            };
            head.since = since;
            let lives = r.lives("value", &head.name, since, &raws);
            for (value, life) in head.values.iter_mut().zip(lives) {
                value.life = life;
            }
            head.values.sort_by_key(|v| v.number);
            protocol.enums.insert(head.name.clone(), head);
        }
        for Shape { head, raws } in services {
            let object = head.first().map(|op| op.object.clone()).unwrap_or_default();
            let lives = r.lives("op", &object, 1, &raws);
            for (mut op, life) in head.into_iter().zip(lives) {
                op.life = life;
                let at = format!("op {}", op.full_name());
                if let Some(first) = protocol.ops.insert(op.id, op) {
                    r.problems
                        .add(at, format_args!("has the id of {}", first.full_name()));
                }
            }
        }
        r.default_replies(&protocol.ops);
        protocol.features = r.features;
        protocol.top = protocol
            .lives()
            .flat_map(|(_, life)| [Some(life.since), life.until])
            .flatten()
            .chain(protocol.features.values().map(|f| f.since))
            .max()
            .unwrap_or(1);
        r.problems.into_result()?;
        Ok(protocol)
    }

    /// Every element with a life: `field TargetDef.8`, `value Role.3`, `op 12`.
    pub fn lives(&self) -> impl Iterator<Item = (String, &Life)> {
        let fields = self.messages.values().flat_map(|m| {
            m.fields
                .iter()
                .map(|f| (format!("field {}.{}", m.name, f.number), &f.life))
        });
        let values = self.enums.values().flat_map(|e| {
            e.values
                .iter()
                .map(|v| (format!("value {}.{}", e.name, v.number), &v.life))
        });
        let ops = self
            .ops
            .values()
            .map(|op| (format!("op {}", op.id), &op.life));
        fields.chain(values).chain(ops)
    }
}
