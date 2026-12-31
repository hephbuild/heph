//! The rules that need the whole schema. Each stands for something a developer can forget, and each
//! has a bad schema in `tests/gen.rs`.

use crate::ledger::{Exception, Ledger};
use crate::model::{Fallback, Gate, Label, Life, Op, OpKind, Payload, Protocol, Scope, Side, Type};
use crate::{Marks, Problems, digest};
use std::collections::{BTreeMap, BTreeSet};

/// The rules on features, ops and messages. `marks` has those that need `protocol/marks.txt`.
pub fn schema(protocol: &Protocol) -> Result<(), Problems> {
    let mut problems = Problems::default();
    features(protocol, &mut problems);
    drops(protocol, &mut problems);
    dropped_roots(protocol, &mut problems);
    default_replies(protocol, &mut problems);
    link_features(protocol, &mut problems);
    abilities(protocol, &mut problems);
    ops(protocol, &mut problems);
    messages(protocol, &mut problems);
    cancel(protocol, &mut problems);
    numbers(protocol, &mut problems);
    problems.into_result()
}

/// The kinds of component a component-scoped feature is about: those whose ops, or whose
/// declaration in `create`'s reply, carry one of its elements.
fn kinds_reached<'a>(protocol: &'a Protocol, feature: &str) -> BTreeSet<&'a str> {
    let carries = |life: &Life| life.gate == Gate::Feature(feature.to_owned());
    let carrying: BTreeSet<&str> = protocol
        .messages
        .values()
        .filter(|m| {
            m.fields.iter().any(|f| {
                let values = f.ty.enumeration().and_then(|e| protocol.enums.get(e));
                carries(&f.life)
                    || values.is_some_and(|e| e.values.iter().any(|v| carries(&v.life)))
            })
        })
        .map(|m| m.name.as_str())
        .collect();
    let holds = |root: &str| {
        let reach = protocol.reach(root);
        reach.iter().any(|m| carrying.contains(m.as_str()))
    };
    let mut kinds = BTreeSet::new();
    for op in protocol.ops.values() {
        let object = protocol.objects.get(&op.object);
        let Some(kind) = object.and_then(|o| o.kind.as_deref()) else {
            continue;
        };
        let roots = [op.request.message(), op.reply.message()];
        if carries(&op.life) || roots.into_iter().flatten().any(holds) {
            kinds.insert(kind);
        }
    }
    // The arm that declares a component carries its kind's feature.
    for field in protocol.messages.values().flat_map(|m| &m.fields) {
        if let (Gate::Feature(kind), Type::Message(declaration)) = (&field.life.gate, &field.ty)
            && protocol.is_kind(kind)
            && holds(declaration)
        {
            kinds.insert(kind);
        }
    }
    kinds
}

fn features(protocol: &Protocol, problems: &mut Problems) {
    let carried: BTreeSet<&str> = protocol
        .lives()
        .filter_map(|(_, life)| match &life.gate {
            Gate::Feature(name) => Some(name.as_str()),
            Gate::Base | Gate::Replaces(_) => None,
        })
        .collect();
    let mut by_number: BTreeMap<u32, &str> = BTreeMap::new();
    for f in protocol.features.values() {
        let name = f.name.as_str();
        let at = format!("feature {name}");
        let marker = f.fallback == Fallback::Marker;
        match (marker, carried.contains(name)) {
            (false, false) => problems.add(&at, "has no element; only a `marker` has none"),
            (true, true) => {
                problems.add(&at, "is a `marker`, so nothing in the schema may carry it");
            }
            _ => {}
        }
        if marker && f.link {
            problems.add(
                &at,
                "is a `marker` marked `link`; a convention never depends on the link",
            );
        }
        if f.scope == Scope::Component {
            if f.side == Side::Heph {
                problems.add(&at, "has the scope `component`, but heph has no components");
            }
            let kinds: Vec<&str> = kinds_reached(protocol, name).into_iter().collect();
            if !marker && kinds.len() != 1 {
                problems.add(
                    &at,
                    format_args!(
                        "has the scope `component`, so its elements have to belong to one kind of component, not to [{}]",
                        kinds.join(", ")
                    ),
                );
            }
        }
        // Number 1 is the whole first protocol, so it may add many features.
        if f.since > 1
            && let Some(other) = by_number.insert(f.since, name)
        {
            problems.add(
                &at,
                format_args!(
                    "is of number {}, and so is {other}; each number adds one feature",
                    f.since
                ),
            );
        }
    }
    for object in protocol.objects.values() {
        let at = format!("object {}", object.name);
        let Some(kind) = &object.kind else {
            if object.component {
                problems.add(&at, "is a component of no `kind`");
            }
            continue;
        };
        let known = protocol
            .features
            .get(kind)
            .is_some_and(|f| f.side == Side::Plugin && f.scope == Scope::Connection);
        if !known || !protocol.is_kind(kind) || object.exported_by != Side::Plugin {
            problems.add(&at, format_args!(
                "its `kind` is `{kind}`, which has to be a connection feature of the plugin with a component object, on an object the plugin exports"
            ));
        }
    }
}

/// What `drop` and `default` are allowed on.
fn drops(protocol: &Protocol, problems: &mut Problems) {
    const DEFAULT: &str = "is of a feature with a `default` reply, which only an op has";
    let fallback = |life: &Life| {
        let feature = protocol.features.get(life.feature.as_ref()?)?;
        Some((&feature.fallback, protocol.is_kind(&feature.name)))
    };
    let nested: BTreeSet<&str> = protocol
        .messages
        .values()
        .flat_map(|m| &m.fields)
        .filter(|f| matches!(f.label, Label::Repeated | Label::Map))
        .filter_map(|f| f.ty.message())
        .collect();
    for message in protocol.messages.values() {
        for field in &message.fields {
            let at = format!("field {}.{}", message.name, field.name);
            match fallback(&field.life) {
                Some((Fallback::Default { .. }, _)) => problems.add(&at, DEFAULT),
                Some((Fallback::Drop { old_meaning }, false))
                    if nested.contains(message.name.as_str()) && old_meaning.trim().is_empty() =>
                {
                    problems.add(&at, "is dropped from a message that sits in a list or a map; its feature has to say what that meant before (`old_meaning`)");
                }
                _ => {}
            }
        }
    }
    for op in protocol.ops.values() {
        if let Some((Fallback::Drop { .. }, false)) = fallback(&op.life) {
            problems.add(format_args!("op {}", op.full_name()), "is of a feature with `drop`; an op takes `default` or `refuse`, unless it belongs to a kind of component");
        }
    }
    for value in protocol.enums.values().flat_map(|e| &e.values) {
        if let Some((Fallback::Default { .. }, _)) = fallback(&value.life) {
            problems.add(format_args!("value {}", value.name), DEFAULT);
        }
    }
}

/// A message whose oneof lost its arm is left out of what holds it. An op's own request or reply is
/// in nothing, so there would be no message to send.
fn dropped_roots(protocol: &Protocol, problems: &mut Problems) {
    let drops = |life: &Life| {
        let feature = life.feature.as_ref().and_then(|f| protocol.features.get(f));
        feature.is_some_and(|f| matches!(f.fallback, Fallback::Drop { .. }))
    };
    // Which messages can be left without an arm: directly, then through those they hold as one.
    let mut lost: BTreeSet<&str> = BTreeSet::new();
    let mut grown = true;
    while grown {
        grown = false;
        for message in protocol.messages.values().filter(|m| !m.unset) {
            let loses = message.fields.iter().any(|f| {
                let values = f.ty.enumeration().and_then(|e| protocol.enums.get(e));
                matches!(f.label, Label::Oneof(_))
                    && (drops(&f.life)
                        || values.is_some_and(|e| e.values.iter().any(|v| drops(&v.life)))
                        || f.ty.message().is_some_and(|inner| lost.contains(inner)))
            });
            grown |= loses && lost.insert(&message.name);
        }
    }
    for op in protocol.ops.values() {
        for payload in [&op.request, &op.reply] {
            if let Some(name) = payload.message().filter(|name| lost.contains(name)) {
                problems.add(
                    format_args!("op {}", op.full_name()),
                    format_args!("sends {name} itself, whose oneof can lose its arm to a `drop`, and then there is nothing to send; put it into a list, or mark it `unset`"),
                );
            }
        }
    }
}

/// A `default` reply is written as the number that added its feature has it. No converter is applied
/// to it, so no later number may retire anything in it.
fn default_replies(protocol: &Protocol, problems: &mut Problems) {
    for op in protocol.ops.values() {
        let feature = op
            .life
            .feature
            .as_ref()
            .and_then(|f| protocol.features.get(f));
        let Some(feature) = feature.filter(|f| matches!(f.fallback, Fallback::Default { .. }))
        else {
            continue;
        };
        let reach = op.reply.message().map(|reply| protocol.reach(reply));
        for name in reach.iter().flatten() {
            let Some(message) = protocol.messages.get(name) else {
                continue;
            };
            let fields = message.fields.iter().map(|f| (&f.name, &f.life));
            let enums = message.fields.iter().filter_map(|f| {
                let e = protocol.enums.get(f.ty.enumeration()?)?;
                Some(e.values.iter().map(|v| (&v.name, &v.life)))
            });
            for (element, life) in fields.chain(enums.flatten()) {
                if let Some(until) = life.until.filter(|until| *until > feature.since) {
                    problems.add(
                        format_args!("feature {}", feature.name),
                        format_args!("its `default` reply is as number {} has it, but {until} retires {name}.{element}, and no converter is applied to a stated reply", feature.since),
                    );
                }
            }
        }
    }
}

/// Only heph knows what a relay between the two sides can carry, so only heph can hold back what
/// needs a `link` feature of the plugin.
fn link_features(protocol: &Protocol, problems: &mut Problems) {
    let of_link = |life: &Life| {
        let feature = protocol.features.get(life.feature.as_ref()?)?;
        (feature.link && feature.side == Side::Plugin).then_some(feature.name.as_str())
    };
    let sent = protocol.ops.values().filter_map(|op| match op.to {
        Side::Plugin => op.reply.message(),
        Side::Heph => op.request.message(),
    });
    let sent: BTreeSet<String> = sent.flat_map(|root| protocol.reach(root)).collect();
    for message in sent.iter().filter_map(|name| protocol.messages.get(name)) {
        for field in &message.fields {
            let values = field.ty.enumeration().and_then(|e| protocol.enums.get(e));
            let values = values.into_iter().flat_map(|e| &e.values);
            let lives = std::iter::once(&field.life).chain(values.map(|v| &v.life));
            for feature in lives.filter_map(of_link).collect::<BTreeSet<_>>() {
                problems.add(
                    format_args!("field {}.{}", message.name, field.name),
                    format_args!("needs `{feature}`, a `link` feature of the plugin, and the plugin sends it; it cannot know what a relay carries, so such a feature may only mark what heph sends"),
                );
            }
        }
    }
}

/// An author opts into an ability by implementing its ops, on the component itself. An ability
/// without an op, or with one on another object, would need another way, and none is generated.
fn abilities(protocol: &Protocol, problems: &mut Problems) {
    let is_component = |object: &str| protocol.objects.get(object).is_some_and(|o| o.component);
    for ability in protocol.features.values() {
        if ability.scope != Scope::Component || ability.side != Side::Plugin {
            continue;
        }
        let ops = protocol.ops.values();
        let ops: Vec<_> = ops
            .filter(|op| op.life.feature.as_ref() == Some(&ability.name))
            .collect();
        if ops.is_empty() {
            problems.add(
                format_args!("feature {}", ability.name),
                "has the scope `component` and no op; a component opts in by implementing one",
            );
        }
        for op in ops.iter().filter(|op| !is_component(&op.object)) {
            problems.add(
                format_args!("op {}", op.full_name()),
                format_args!(
                    "belongs to the ability `{}`, so it has to be on the component itself, not on `{}`",
                    ability.name, op.object
                ),
            );
        }
    }
}

fn ops(protocol: &Protocol, problems: &mut Problems) {
    for op in protocol.ops.values() {
        let at = format!("op {}", op.full_name());
        let feature = op
            .life
            .feature
            .as_ref()
            .and_then(|f| protocol.features.get(f));
        let of_kind = feature.is_some_and(|f| protocol.is_kind(&f.name));
        if op.to == Side::Plugin {
            if op.kind == OpKind::Call {
                problems.add(&at, "is a `call` with a reply toward a plugin; it has to be a `start`, since a plugin's host may have to wait for its guest");
            }
            let object = protocol.objects.get(&op.object);
            let kind = object.and_then(|o| o.kind.as_deref());
            match feature {
                Some(f) if !of_kind && f.scope != Scope::Component => {
                    problems.add(&at, format_args!("goes to a plugin under `{}`, which is neither a kind of component nor of scope `component`", f.name));
                }
                Some(f) if of_kind && kind != Some(f.name.as_str()) => problems.add(
                    &at,
                    format_args!("belongs to the kind `{}`, but its object does not", f.name),
                ),
                None if kind.is_some() => problems.add(&at, "belongs to a kind of component, so it needs that kind's feature, or an ability's"),
                _ => {}
            }
        }
        if let Some(f) = feature
            && f.side != op.to
        {
            problems.add(
                &at,
                format_args!(
                    "is served by {}, but `{}` is a feature of {}",
                    op.to.as_str(),
                    f.name,
                    f.side.as_str()
                ),
            );
        }
        match (op.kind, &op.reply) {
            (OpKind::OneWay, Payload::Message(_) | Payload::Raw) => {
                problems.add(&at, "is one-way, so its reply has to be `heph.None`");
            }
            (OpKind::Call | OpKind::Start, Payload::None) => problems.add(&at, "replies with nothing; give it a reply message, so that a later number can add to it"),
            _ => {}
        }
        if op.request == Payload::None {
            problems.add(
                &at,
                "has no request; give it a request message, so that a later number can add to it",
            );
        }
        if op.kind == OpKind::OneWay
            && let Some(request) = op.request.message()
        {
            for name in protocol.reach(request) {
                let fields = protocol
                    .messages
                    .get(&name)
                    .into_iter()
                    .flat_map(|m| &m.fields);
                for field in fields.filter(|f| f.ty.reference().is_some()) {
                    problems.add(
                        &at,
                        format_args!(
                            "is one-way, so it carries no reference, but {name}.{} is one",
                            field.name
                        ),
                    );
                }
            }
        }
    }
    retired_ops(protocol, problems);
    let highest = protocol.ops.keys().next_back().copied().unwrap_or(0);
    for id in 1..=highest {
        match (protocol.ops.get(&id), protocol.unused_ops.contains(&id)) {
            (None, false) => problems.add(
                format_args!("op {id}"),
                "is skipped; an id that stands for nothing is listed in `unused_op`",
            ),
            (Some(op), true) => problems.add(
                format_args!("op {}", op.full_name()),
                format_args!("has the id {id}, which `unused_op` says never to use"),
            ),
            _ => {}
        }
    }
}

/// An op that a number retires is replaced by one op, or by none. A converter then has one message
/// to make another one from, sent the same way.
fn retired_ops(protocol: &Protocol, problems: &mut Problems) {
    const INSTEAD: &str =
        "keep the old op, and put the new one beside it with a feature of its own";
    let mut retired: BTreeMap<(&str, u32), Vec<&Op>> = BTreeMap::new();
    for op in protocol.ops.values() {
        if let Some(until) = op.life.until {
            retired.entry((&op.object, until)).or_default().push(op);
        }
    }
    let names = |ops: &[&Op]| {
        let names: Vec<_> = ops.iter().map(|op| op.full_name()).collect();
        names.join(" and ")
    };
    for ((object, number), old) in retired {
        let is_new = |op: &&Op| {
            let took_over = matches!(op.life.gate, Gate::Replaces(_));
            op.object == object && op.life.since == number && took_over
        };
        let new: Vec<&Op> = protocol.ops.values().filter(is_new).collect();
        for op in old.iter().chain(&new) {
            if op.request == Payload::Raw || op.reply == Payload::Raw {
                problems.add(
                    format_args!("op {}", op.full_name()),
                    format_args!("has a raw payload, and {number} retires {}: no converter is applied to raw bytes, so an older peer could not call it any more; {INSTEAD}", names(&old)),
                );
            }
        }
        let (old, new) = match (old.as_slice(), new.as_slice()) {
            (_, []) => continue,
            ([old], [new]) => (*old, *new),
            ([_], _) => {
                problems.add(
                    format_args!("op {}", names(&old)),
                    format_args!("became {} with number {number}, and nothing says which of them an older peer's call is for; {INSTEAD}", names(&new)),
                );
                continue;
            }
            _ => {
                problems.add(
                    format_args!("ops {}", names(&old)),
                    format_args!("are retired by number {number}, which has {} in their place, and nothing says which of them it took over from; keep the old ops, and put the new one beside them with a feature of its own, or retire them by two numbers", names(&new)),
                );
                continue;
            }
        };
        let at = format!("op {}", new.full_name());
        if old.kind != new.kind {
            problems.add(
                &at,
                format_args!("is a `{}`, and {}, which it takes over from, is a `{}`: a peer that sent the one cannot take the answer of the other; {INSTEAD}", new.kind.as_str(), old.full_name(), old.kind.as_str()),
            );
        }
        let feature = old.life.feature.as_ref();
        let feature = feature.and_then(|f| protocol.features.get(f));
        if let Some(feature) = feature.filter(|f| matches!(f.fallback, Fallback::Default { .. })) {
            problems.add(
                &at,
                format_args!("takes over from {}, whose feature `{}` has a `default` reply, and no converter is applied to a stated reply; {INSTEAD}", old.full_name(), feature.name),
            );
        }
    }
}

fn messages(protocol: &Protocol, problems: &mut Problems) {
    for message in protocol.messages.values() {
        if message.unset && message.oneofs().is_empty() {
            problems.add(
                format_args!("message {}", message.name),
                "is marked `unset`, but has no oneof",
            );
        }
        for field in &message.fields {
            let at = format!("field {}.{}", message.name, field.name);
            if field.name.split('_').any(|word| word == "json") {
                problems.add(
                    &at,
                    "carries JSON, which the digest cannot see into; use a message",
                );
            }
            if message.view {
                if field.ty == Type::Scalar("bytes") {
                    problems.add(
                        &at,
                        "is `bytes` in a message read as a view; bytes are moved by a `raw` op",
                    );
                }
                if let Some(inner) = field.ty.message()
                    && protocol.messages.get(inner).is_some_and(|m| !m.view)
                {
                    problems.add(
                        &at,
                        format_args!(
                            "is a {inner}, which is not marked `view`, in a message that is"
                        ),
                    );
                }
            }
            if let Some(object) = field.ty.reference()
                && object != "component"
                && !protocol.objects.contains_key(object)
            {
                problems.add(
                    &at,
                    format_args!("names the object `{object}`, which there is not"),
                );
            }
            if field.secret && field.ty.reference().is_some() {
                problems.add(
                    &at,
                    "is a reference marked `secret`; a position hides nothing",
                );
            }
            if let Some(record) = &field.records
                && !protocol.messages.get(record).is_some_and(|m| m.file)
            {
                problems.add(
                    &at,
                    format_args!("is a file of `{record}`, which is no message marked `file`"),
                );
            }
        }
    }
}

/// The message the link sends to cancel an op. Nothing answers it, so nothing about it may fail.
fn cancel(protocol: &Protocol, problems: &mut Problems) {
    let marked: Vec<&str> = protocol
        .messages
        .values()
        .filter(|m| m.cancel)
        .map(|m| m.name.as_str())
        .collect();
    let [name] = marked.as_slice() else {
        problems.add(
            "the cancel message",
            format_args!(
                "one message is marked `cancel`, not [{}]",
                marked.join(", ")
            ),
        );
        return;
    };
    let reach = protocol.reach(name);
    for message in reach.iter().filter_map(|m| protocol.messages.get(m)) {
        for field in &message.fields {
            let at = format!("field {}.{}", message.name, field.name);
            if matches!(field.ty, Type::Ref(_)) {
                problems.add(&at, "is a reference in the cancel message, which has none");
            }
            let values = field.ty.enumeration().and_then(|e| protocol.enums.get(e));
            let lives = values
                .into_iter()
                .flat_map(|e| e.values.iter().map(|v| &v.life))
                .chain([&field.life]);
            for feature in lives.filter_map(|life| life.feature.as_ref()) {
                if protocol
                    .features
                    .get(feature)
                    .is_some_and(|f| !matches!(f.fallback, Fallback::Drop { .. }))
                {
                    problems.add(&at, format_args!(
                        "holds what `{feature}` adds, which has to be `drop`: a cancel is sent whatever its receiver knows"
                    ));
                }
            }
        }
    }
}

/// Numbers rise by one, and each adds or retires something.
fn numbers(protocol: &Protocol, problems: &mut Problems) {
    let mut used: BTreeSet<u32> = protocol.features.values().map(|f| f.since).collect();
    for (_, life) in protocol.lives() {
        used.insert(life.since);
        used.extend(life.until);
    }
    for number in (1..=protocol.top).filter(|n| !used.contains(n)) {
        problems.add(
            format_args!("number {number}"),
            "adds and retires nothing, but a higher number is used",
        );
    }
}

/// The marks against the schema, and the rules on features that depend on a mark.
pub fn marks(protocol: &Protocol, marks: &Marks) -> Result<(), Problems> {
    let mut problems = Problems::default();
    let p = &mut problems;
    let on_messages = marks
        .identity
        .iter()
        .chain(&marks.display_only)
        .chain(marks.no_key.keys());
    for name in on_messages.filter(|name| !protocol.messages.contains_key(*name)) {
        p.add(
            format_args!("the mark on {name}"),
            "there is no such message",
        );
    }
    let on_fields = marks
        .keyed
        .iter()
        .chain(&marks.not_keyed)
        .chain(marks.run_sees.keys())
        .chain(marks.run_unseen.keys());
    for name in on_fields {
        let field = name
            .rsplit_once('.')
            .and_then(|(m, f)| protocol.messages.get(m)?.field(f));
        if field.is_none() {
            p.add(format_args!("the mark on {name}"), "there is no such field");
        }
    }

    // Everything a target's identity can hold, up to what is only shown.
    let mut identity: BTreeSet<&str> = BTreeSet::new();
    let mut todo: Vec<&str> = marks.identity.iter().map(String::as_str).collect();
    while let Some(name) = todo.pop() {
        if marks.display_only.contains(name) || !identity.insert(name) {
            continue;
        }
        let fields = protocol
            .messages
            .get(name)
            .into_iter()
            .flat_map(|m| &m.fields);
        todo.extend(fields.filter_map(|f| f.ty.message()));
    }

    for message in protocol.messages.values() {
        let name = message.name.as_str();
        let at = format!("message {name}");
        let in_key = identity.contains(name);
        let listed = [
            in_key,
            marks.display_only.contains(name),
            marks.no_key.contains_key(name),
        ];
        match listed.iter().filter(|l| **l).count() {
            0 => p.add(&at, "is neither part of a target's identity, nor `display_only`, nor `no_key` with a reason"),
            1 => {}
            _ => p.add(&at, "is more than one of: part of a target's identity, `display_only`, `no_key`"),
        }
        for field in &message.fields {
            field_marks(protocol, marks, message, in_key, field, p);
        }
    }
    enum_drops(protocol, marks, p);
    heph_defaults(protocol, marks, p);
    problems.into_result()
}

/// Whether a run can tell that `field` is left out, by `protocol/marks.txt`. `None` when the file does
/// not say.
fn run_can_tell(marks: &Marks, field: &str) -> Option<bool> {
    if marks.run_sees.contains_key(field) {
        return Some(true);
    }
    marks.run_unseen.contains_key(field).then_some(false)
}

/// Refuses `drop` for a field that changes what a run sees, and for one that nothing is said about.
fn dropped_for_a_run(marks: &Marks, field: &str, feature: &str, p: &mut Problems) {
    let at = format!("field {field}");
    match run_can_tell(marks, field) {
        Some(false) => {}
        Some(true) => p.add(at, format_args!("changes what a run sees, so `{feature}` cannot be `drop`: a run would go on without it, and be stored under the key of one that had it")),
        None => p.add(at, format_args!("is left out by `{feature}` where it is off, and is neither `run_sees` nor `run_unseen` in protocol/marks.txt: say whether a run can tell")),
    }
}

/// An op of heph with a `default` reply answers a run with that reply where heph does not serve it.
fn heph_defaults(protocol: &Protocol, marks: &Marks, p: &mut Problems) {
    for op in protocol.ops.values().filter(|op| op.to == Side::Heph) {
        let Some(feature) = &op.life.feature else {
            continue;
        };
        let default = protocol
            .features
            .get(feature)
            .is_some_and(|f| matches!(f.fallback, Fallback::Default { .. }));
        let Some(reply) = op.reply.message().filter(|_| default) else {
            continue;
        };
        let at = format!("op {}", op.full_name());
        for name in protocol.reach(reply) {
            if marks.display_only.contains(&name) {
                continue;
            }
            let fields = protocol
                .messages
                .get(&name)
                .into_iter()
                .flat_map(|m| &m.fields);
            for field in fields {
                let key = format!("{name}.{}", field.name);
                match run_can_tell(marks, &key) {
                    Some(false) => {}
                    Some(true) => p.add(&at, format_args!("answers a run with {key}, which changes what it sees, so `{feature}` cannot be `default`: the run would be stored under the key of one that heph answered")),
                    None => p.add(&at, format_args!("has the `default` reply of `{feature}` where that is off, and {key} is neither `run_sees` nor `run_unseen` in protocol/marks.txt: say whether a run can tell")),
                }
            }
        }
    }
}

/// The feature that drops an element, with its `old_meaning`. `None` when the element has no feature,
/// when its feature has another fallback, or when the feature is a kind of component.
fn dropped_by<'a>(protocol: &'a Protocol, life: &Life) -> Option<(&'a str, &'a str)> {
    let feature = protocol.features.get(life.feature.as_ref()?)?;
    match &feature.fallback {
        Fallback::Drop { old_meaning } if !protocol.is_kind(&feature.name) => {
            Some((&feature.name, old_meaning.trim()))
        }
        _ => None,
    }
}

fn field_marks(
    protocol: &Protocol,
    marks: &Marks,
    message: &crate::model::Message,
    in_key: bool,
    field: &crate::model::Field,
    p: &mut Problems,
) {
    let key = format!("{}.{}", message.name, field.name);
    let at = format!("field {key}");
    let shown = marks.display_only.contains(&message.name);
    let (keyed, not_keyed) = (marks.keyed.contains(&key), marks.not_keyed.contains(&key));
    match (in_key, keyed, not_keyed) {
        (_, true, true) => p.add(&at, "is marked both `keyed` and `not_keyed`"),
        (true, false, false) => p.add(
            &at,
            "is of a message with a target's identity, and is neither `keyed` nor `not_keyed`",
        ),
        (false, true, _) if shown => {
            p.add(&at, "is `keyed`, in a message that is `display_only`");
        }
        (false, true, _) | (false, _, true) => p.add(
            &at,
            "is marked, but its message is no part of a target's identity",
        ),
        _ => {}
    }
    let run_sees = marks.run_sees.contains_key(&key);
    let run_unseen = marks.run_unseen.contains_key(&key);
    if run_sees && run_unseen {
        p.add(&at, "is marked both `run_sees` and `run_unseen`");
    }
    if run_sees || run_unseen {
        if keyed {
            p.add(
                &at,
                "is `keyed`, and says what a run sees: `run_sees` and `run_unseen` are for what no key holds",
            );
        }
        if shown {
            p.add(
                &at,
                "says what a run sees, in a message that is `display_only`",
            );
        }
    }
    if keyed && let Some(inner) = field.ty.message() {
        if marks.display_only.contains(inner) {
            p.add(
                &at,
                format_args!("is `keyed`, but {inner} is `display_only`"),
            );
        }
        let open = keyed_reach(protocol, marks, inner)
            .into_iter()
            .find(|m| protocol.messages.get(*m).is_some_and(|m| m.unset));
        if let Some(open) = open {
            p.add(&at, format_args!("is `keyed`, but reaches {open}, which is `unset`: a dropped arm would leave the key as it was"));
        }
    }
    if keyed && field.life.until.is_some() {
        p.add(
            &at,
            "is `keyed`, so no number may retire it: a converter would respell the key",
        );
    }
    let Some((feature, old_meaning)) = dropped_by(protocol, &field.life) else {
        return;
    };
    if keyed {
        p.add(&at, format_args!("is `keyed`, so `{feature}` cannot be `drop`: an older heph has to refuse a def whose key it cannot compute"));
    } else if !shown {
        dropped_for_a_run(marks, &key, feature, p);
    }
    if matches!(field.label, Label::Oneof(_)) && !message.unset && !shown {
        p.add(
            &at,
            "is a oneof's arm with `drop`, in a message that is neither `display_only` nor `unset`",
        );
    }
    if in_key && old_meaning.is_empty() {
        p.add(&at, "is dropped from a message with a target's identity; its feature has to say what that meant before (`old_meaning`)");
    }
}

/// The messages whose content a key holds when it holds a `root`: `root`, and what it reaches through
/// fields that are not marked `not_keyed`. The field that holds a failed run's `Error` is marked so.
fn keyed_reach<'a>(protocol: &'a Protocol, marks: &Marks, root: &'a str) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    let mut todo = vec![root];
    while let Some(name) = todo.pop() {
        let Some(message) = protocol.messages.get(name) else {
            continue;
        };
        if !seen.insert(name) {
            continue;
        }
        let keyed = message
            .fields
            .iter()
            .filter(|f| !marks.not_keyed.contains(&format!("{name}.{}", f.name)));
        todo.extend(keyed.filter_map(|f| f.ty.message()));
    }
    seen
}

/// An enum value is dropped with the field that holds it, so every such field has to allow that.
fn enum_drops(protocol: &Protocol, marks: &Marks, p: &mut Problems) {
    for (name, enumeration) in &protocol.enums {
        for value in &enumeration.values {
            let Some((feature, _)) = dropped_by(protocol, &value.life) else {
                continue;
            };
            for message in protocol.messages.values() {
                // A cancel without its reason is a plain one.
                if marks.display_only.contains(&message.name) || message.cancel {
                    continue;
                }
                for field in &message.fields {
                    let arm = message.unset && matches!(field.label, Label::Oneof(_));
                    if field.ty.enumeration() != Some(name) {
                        continue;
                    }
                    if arm {
                        let key = format!("{}.{}", message.name, field.name);
                        dropped_for_a_run(marks, &key, feature, p);
                    } else {
                        p.add(format_args!("value {}", value.name), format_args!(
                            "has `drop`, but {}.{} holds it, which is neither in a `display_only` message nor an arm of an `unset` one",
                            message.name, field.name
                        ));
                    }
                }
            }
        }
    }
}

/// Recomputes the digest of every number in `ledger` from the schema. A difference means that
/// something merged was changed:
/// - an element was edited or removed;
/// - an element joined a merged feature;
/// - a new element has neither a feature nor `since`, which reads as part of number 1.
///
/// An exception demands the digest it records in place of the ledger's.
pub fn merged(
    protocol: &Protocol,
    converters: &BTreeMap<u32, [u8; 32]>,
    ledger: &Ledger,
    exceptions: &[Exception],
) -> Result<(), Problems> {
    let mut problems = Problems::default();
    let mut previous = digest::ZERO;
    for entry in &ledger.0 {
        let lines = digest::lines(protocol, converters, entry.number);
        let computed = digest::next(previous, &lines);
        let recomputed = exceptions.iter().find_map(|e| match e {
            Exception::Recomputed { number, digest, .. } if *number == entry.number => {
                Some(*digest)
            }
            _ => None,
        });
        let wanted = recomputed.unwrap_or(entry.digest);
        if computed != wanted {
            problems.add(format_args!("number {}", entry.number), format_args!(
                "its elements and its converter's vectors give the digest {}, not {}: something merged was changed, or something new has neither a feature nor `since`",
                digest::hex(&computed), digest::hex(&wanted)
            ));
        }
        // The line is the value: what follows builds on what was published.
        previous = entry.digest;
    }
    problems.into_result()
}
