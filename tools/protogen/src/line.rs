//! What `reshapes.rs` has for an op that took over from another one, by the same number.
//!
//! An older peer has the old op alone. What it sends arrives as the new op, and what is sent to it
//! leaves as the old one. So a payload can change its type on the way: the converter file has a
//! function for each direction of the request and of the reply, and the payload is an enum with one
//! message for each op of the line.
//!
//! It also has code for an op that went away with nothing in its place. An older peer still calls
//! that op, and the one function that the converter file has for it answers.

#![allow(
    clippy::let_underscore_must_use,
    reason = "writing into a `String` cannot fail"
)]

use crate::codec::{Form, camel, path};
use crate::model::{Op, Payload, Protocol};
use crate::reshape::{reached_by, steps};
use std::fmt::Write as _;

/// The request of an op, or its reply.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Request,
    Reply,
}

impl Part {
    pub(crate) const BOTH: [Self; 2] = [Self::Request, Self::Reply];

    pub(crate) fn of(self, op: &Op) -> &Payload {
        match self {
            Self::Request => &op.request,
            Self::Reply => &op.reply,
        }
    }

    /// As in the name of a type.
    pub(crate) fn camel(self) -> &'static str {
        match self {
            Self::Request => "Request",
            Self::Reply => "Reply",
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Reply => "reply",
        }
    }

    /// The end of a converter's name.
    fn suffix(self) -> &'static str {
        match self {
            Self::Request => "",
            Self::Reply => "_reply",
        }
    }
}

/// The function that takes this part of `old` up to `new`, or down from it. A request comes *in*
/// from an older peer as `old`'s, and goes *out* to it as `new`'s. Its reply goes the other way.
fn converter(old: &Op, new: &Op, part: Part, is_up: bool) -> String {
    let (way, op) = if is_up == (part == Part::Request) {
        ("inbound", old)
    } else {
        ("outbound", new)
    };
    format!("{way}_{}_{}{}", op.object, op.name, part.suffix())
}

/// The functions of `trait ReshapeNNNN` for the ops that `number` replaced, each with its comment.
pub(crate) fn contract(protocol: &Protocol, number: u32) -> Vec<String> {
    let mut out = Vec::new();
    let before = number.saturating_sub(1);
    let new = protocol.ops.values().filter(|op| op.life.since == number);
    for (old, new) in new.filter_map(|new| Some((protocol.replaced(new)?, new))) {
        // The order in which a call needs them: first one that comes in, then one that goes out.
        for (part, is_up) in [
            (Part::Request, true),
            (Part::Reply, false),
            (Part::Request, false),
            (Part::Reply, true),
        ] {
            let (Some(from), Some(to)) = (part.of(old).message(), part.of(new).message()) else {
                continue;
            };
            let (from, to) = if is_up { (from, to) } else { (to, from) };
            let (old_name, new_name, part_name) = (old.full_name(), new.full_name(), part.as_str());
            let says = match (part, is_up) {
                (Part::Request, true) => {
                    format!(
                        "A peer at {before} calls `{old_name}`: its {part_name} for `{new_name}`."
                    )
                }
                (Part::Reply, false) => format!("The {part_name} that this peer gets."),
                (Part::Request, false) => {
                    format!(
                        "`{new_name}` goes to a peer at {before}: its {part_name} for `{old_name}`."
                    )
                }
                (Part::Reply, true) => format!("The {part_name} that this peer gave."),
            };
            out.push(format!(
                "    /// {says} Both messages are as {number} has them.\n    \
                 fn {name}(&self, m: {from}, hop: &mut Hop<'_>) -> Result<{to}, Refuse>;\n",
                name = converter(old, new, part, is_up),
                from = path(Form::Wire, from),
                to = path(Form::Wire, to),
            ));
        }
    }
    let gone = protocol.ops.values();
    for op in gone.filter(|op| protocol.removed(op) == Some(number)) {
        let Some(request) = op.request.message() else {
            continue;
        };
        let (gets, says, reply) = match op.reply.message() {
            Some(reply) => (
                ": what it gets",
                format!("Both messages are as {number} has them."),
                path(Form::Wire, reply),
            ),
            None => (
                "",
                format!("The message is as {number} has it."),
                "()".to_owned(),
            ),
        };
        let ends = if protocol.names_references(request, |_| true) {
            " The references in the request end here."
        } else {
            ""
        };
        out.push(format!(
            "    /// A peer at {before} calls `{full}`, which {number} has no more{gets}.\n    \
             /// {says}{ends}\n    \
             fn {name}(&self, m: {request}, hop: &mut Hop<'_>) -> Result<{reply}, Refuse>;\n",
            full = op.full_name(),
            name = answers(op),
            request = path(Form::Wire, request),
        ));
    }
    out
}

/// The function that answers for an op that is gone.
fn answers(op: &Op) -> String {
    format!("inbound_{}_{}", op.object, op.name)
}

/// The type that `ops.rs` names for an op that is gone: `HephPalette`.
pub(crate) fn removal_of(op: &Op) -> String {
    format!("{}{}", camel(&op.object), camel(&op.name))
}

/// `impl Removal`, for an op that `until` took away with nothing in its place.
pub(crate) fn removal(out: &mut String, protocol: &Protocol, op: &Op, until: u32) {
    let (name, full) = (removal_of(op), op.full_name());
    let takes_over = protocol.replaced(op).is_some();
    // What crosses, and how the one message in it that the converter knows is written.
    let mut payload = |part: Part| {
        let message = part.of(op).message()?;
        if !takes_over {
            return Some(path(Form::Wire, message));
        }
        let way = format!("{name}{}", part.camel());
        carried(out, protocol, op, part, &way);
        Some(way)
    };
    let request = payload(Part::Request).unwrap_or_default();
    let reply = payload(Part::Reply);
    let (own, message) = (camel(&op.name), op.request.message().unwrap_or_default());
    let (mut unpack, mut pack) = (String::new(), String::new());
    if takes_over {
        // Every step up to the last op has run.
        unpack = format!(
            "        let {request}::{own}(m) = m else {{\n            \
             return Err(Refuse::malformed(\"an op of an older number\").of({message:?}));\n        }};\n"
        );
        if let Some(reply) = &reply {
            pack = format!(".map({reply}::{own})");
        }
    }
    let _ = write!(
        out,
        "\n/// `{full}`, which {until} has no more.\n#[derive(Debug)]\npub enum {name} {{}}\n\n\
         impl Removal for {name} {{\n    \
         type Request = {request};\n    \
         type Reply = {reply};\n    \
         const REQUEST: Steps<{request}> = {steps};\n    \
         const UNTIL: u32 = {until};\n\n    \
         fn answer(m: Self::Request, hop: &mut Hop<'_>) -> Result<Self::Reply, Refuse> {{\n{unpack}        \
         let answered = revs::R{until:04}.{answers}(m, hop);\n        \
         answered.map_err(|refuse| refuse.of({message:?})){pack}\n    }}\n}}\n",
        reply = reply.as_deref().unwrap_or("()"),
        steps = steps(protocol, op, Part::Request),
        answers = answers(op),
    );
    if let Some(reply) = reply {
        let _ = write!(
            out,
            "\nimpl RemovalReply for {name} {{\n    const REPLY: Steps<{reply}> = {};\n}}\n",
            steps(protocol, op, Part::Reply)
        );
    }
}

/// The enum, whose name is `way`, and its steps.
pub(crate) fn carried(out: &mut String, protocol: &Protocol, op: &Op, part: Part, way: &str) {
    let line = protocol.line(op);
    let message = |op: &Op| part.of(op).message().unwrap_or_default().to_owned();
    let (last, olds) = (
        path(Form::Wire, &message(op)),
        line.iter().rev().skip(1).rev(),
    );
    // The newest number has nothing to say for an op that is gone.
    let pb = if protocol.removed(op).is_none() {
        format!("{} = ", path(Form::Pb, &message(op)))
    } else {
        String::new()
    };
    let mut old_arms = String::new();
    for old in olds {
        let _ = writeln!(
            old_arms,
            "    {}({}) until {},",
            camel(&old.name),
            path(Form::Wire, &message(old)),
            old.life.until.unwrap_or_default(),
        );
    }
    let _ = write!(
        out,
        "\n::plugin_abi::line! {{\n    \
         /// The {part} of `{full}`, and of the ops that were there before it.\n    \
         {way}: {pb}{variant}({last}),\n{old_arms}}}\n",
        part = part.as_str(),
        full = op.full_name(),
        variant = camel(&op.name),
    );

    // Each op's own message is at the older number while the two converter functions run. So these
    // functions come last on the way up, and first on the way down.
    let _ = write!(out, "\nimpl Reshaped for {way} {{\n");
    for is_up in [true, false] {
        let name = if is_up { "up" } else { "down" };
        let mut own = String::new();
        let reached = line
            .iter()
            .filter(|op| !reached_by(protocol, &message(op)).is_empty());
        for op in reached.clone() {
            let _ = writeln!(
                own,
                "            Self::{}(m) => m.{name}(number, hop)?,",
                camel(&op.name)
            );
        }
        if !own.is_empty() {
            let rest = if reached.count() < line.len() {
                "            _ => {}\n"
            } else {
                ""
            };
            own = format!("        match self {{\n{own}{rest}        }}\n");
        }
        let mut turns = String::new();
        for (old, new) in line.iter().zip(line.iter().skip(1)) {
            let (from, to) = if is_up { (old, new) } else { (new, old) };
            let _ = write!(
                turns,
                "            ({number}, Self::{from}(m)) => {{\n                \
                 let turned = revs::R{number:04}.{converter}(std::mem::take(m), hop);\n                \
                 Some(Self::{to}(turned.map_err(|refuse| refuse.of({message:?}))?))\n            }}\n",
                number = new.life.since,
                from = camel(&from.name),
                to = camel(&to.name),
                converter = converter(old, new, part, is_up),
                message = message(from),
            );
        }
        let turn = format!(
            "        let turned = match (number, &mut *self) {{\n{turns}            _ => None,\n        }};\n        \
             if let Some(turned) = turned {{\n            *self = turned;\n        }}\n"
        );
        let (first, then) = if is_up { (own, turn) } else { (turn, own) };
        let _ = write!(
            out,
            "    fn {name}(&mut self, number: u32, hop: &mut Hop<'_>) -> Result<(), Refuse> {{\n\
             {first}{then}        Ok(())\n    }}\n"
        );
    }
    out.push_str("}\n");
}
