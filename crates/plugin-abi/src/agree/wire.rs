//! A [`Hello`] as bytes.
//!
//! This code is written by hand, though every other message is generated.
//! Protobuf libraries differ over bytes that none of them writes. Neither a new
//! version of a library nor another library may change what a hello means. The
//! rules are those of `hello.proto`:
//!
//! Any bytes mean the same to every reader. Each rule is what the protobuf
//! libraries do (Go, C++, Java, Rust); where they differ, the hello is
//! malformed, marked \* here. A reader whose library lets that pass looks for
//! it before it decodes. No sender writes any of it.
//!
//! - A field with a number other than 1 to 7 is skipped, whatever its wire
//!   type and whatever is in it. No later version of the schema makes a hello
//!   malformed over such a field, because older readers skip it.
//! - A field 1 to 7 with another wire type than its own is malformed\*. No
//!   field here can be packed, so a `min` sent as bytes is one of these.
//! - Of `min`, `max`, `digests`, `software` and `refusal`, the last one holds.
//! - A varint is at most 10 bytes long and has at most 64 bits\*. It need not
//!   be the shortest. `min` and `max` are the low 32 bits of theirs.
//! - A key and a length are varints of at most 5 bytes\* and 32 bits\*.
//! - A group is skipped with everything in it, as long as what is in it
//!   follows these rules for varints, keys, lengths and groups. Groups are at
//!   most 100 deep\*.
//! - Malformed are also: field number 0; wire types 6 and 7; the end of a group
//!   that is not open, and a group that is not closed; a field that goes on
//!   behind the end of the message; a string that is not UTF-8 (surrogates and
//!   overlong forms are not), also one that a later field replaces.

use super::{Hello, Malformed, check_hello_len};

const VARINT: u64 = 0;
const FIXED64: u64 = 1;
const BYTES: u64 = 2;
const GROUP: u64 = 3;
const GROUP_END: u64 = 4;
const FIXED32: u64 = 5;

/// How many groups can be open at once.
const GROUPS_MAX: u32 = 100;

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value.to_le_bytes()[0] | 0x80);
        value >>= 7;
    }
    out.push(value.to_le_bytes()[0]);
}

fn put_number(out: &mut Vec<u8>, field: u64, value: u32) {
    if value != 0 {
        put_varint(out, field << 3 | VARINT);
        put_varint(out, u64::from(value));
    }
}

fn put_bytes(out: &mut Vec<u8>, field: u64, value: &[u8]) {
    put_varint(out, field << 3 | BYTES);
    put_varint(out, value.len() as u64);
    out.extend(value);
}

impl Hello {
    /// Fields in the order of their numbers, without those that are empty.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let Hello {
            min,
            max,
            digests,
            provides,
            needs,
            software,
            refusal,
        } = self;
        let mut out = Vec::new();
        put_number(&mut out, 1, *min);
        put_number(&mut out, 2, *max);
        if !digests.is_empty() {
            put_bytes(&mut out, 3, digests);
        }
        for name in provides {
            put_bytes(&mut out, 4, name.as_bytes());
        }
        for name in needs {
            put_bytes(&mut out, 5, name.as_bytes());
        }
        for (field, text) in [(6, software), (7, refusal)] {
            if !text.is_empty() {
                put_bytes(&mut out, field, text.as_bytes());
            }
        }
        out
    }

    /// The hello in `bytes`, by the rules above. It may still be one that
    /// [`Hello::check`] refuses.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        check_hello_len(bytes.len())?;
        decode(bytes).ok_or(Malformed::Undecodable)
    }
}

/// Field 1 of a `create` message, which is what its sender agreed on, read by the same rules and
/// without a look at the others. `None` if it is missing or no bytes, or if the message is not one.
pub(crate) fn agreed(mut message: &[u8]) -> Option<&[u8]> {
    let mut last = None;
    while !message.is_empty() {
        let (field, wire) = key(&mut message)?;
        match (field, value(&mut message, field, wire, GROUPS_MAX)?) {
            (1, Value::Bytes(value)) => last = Some(value),
            (1, _) => return None,
            _ => {}
        }
    }
    last
}

enum Value<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    /// One that no field of a hello has.
    Other,
}

fn decode(mut rest: &[u8]) -> Option<Hello> {
    let text = |bytes: &[u8]| Some(str::from_utf8(bytes).ok()?.to_owned());
    let low = |value: u64| {
        let [a, b, c, d, ..] = value.to_le_bytes();
        u32::from_le_bytes([a, b, c, d])
    };
    let mut hello = Hello::default();
    while !rest.is_empty() {
        let (field, wire) = key(&mut rest)?;
        match (field, value(&mut rest, field, wire, GROUPS_MAX)?) {
            (1, Value::Number(value)) => hello.min = low(value),
            (2, Value::Number(value)) => hello.max = low(value),
            (3, Value::Bytes(value)) => hello.digests = value.to_owned(),
            (4, Value::Bytes(value)) => hello.provides.push(text(value)?),
            (5, Value::Bytes(value)) => hello.needs.push(text(value)?),
            (6, Value::Bytes(value)) => hello.software = text(value)?,
            (7, Value::Bytes(value)) => hello.refusal = text(value)?,
            (1..=7, _) => return None,
            _ => {}
        }
    }
    Some(hello)
}

/// The value behind the key of `field`, with up to `groups` groups in it.
fn value<'a>(rest: &mut &'a [u8], field: u64, wire: u64, groups: u32) -> Option<Value<'a>> {
    match wire {
        VARINT => return Some(Value::Number(varint(rest, 10)?)),
        BYTES => {
            let len = varint(rest, 5)?;
            return Some(Value::Bytes(take(rest, len)?));
        }
        FIXED64 => {
            take(rest, 8)?;
        }
        FIXED32 => {
            take(rest, 4)?;
        }
        GROUP => {
            let groups = groups.checked_sub(1)?;
            loop {
                match key(rest)? {
                    (inner, GROUP_END) if inner == field => break,
                    (inner, wire) => value(rest, inner, wire, groups)?,
                };
            }
        }
        // The end of a group that is not the open one, 6 and 7.
        _ => return None,
    }
    Some(Value::Other)
}

/// The number and the wire type of a field.
fn key(rest: &mut &[u8]) -> Option<(u64, u64)> {
    let key = u32::try_from(varint(rest, 5)?).ok()?;
    let (field, wire) = (key >> 3, key & 7);
    (field != 0).then_some((field.into(), wire.into()))
}

/// A number of at most `len` bytes and 64 bits.
fn varint(rest: &mut &[u8], len: u32) -> Option<u64> {
    let mut value = 0;
    for at in 0..len {
        let (byte, after) = rest.split_first()?;
        *rest = after;
        let bits = u64::from(byte & 0x7f);
        // The tenth byte has room for one more bit.
        if at == 9 && bits > 1 {
            return None;
        }
        value |= bits << (7 * at);
        if *byte < 0x80 {
            return Some(value);
        }
    }
    None
}

fn take<'a>(rest: &mut &'a [u8], len: u64) -> Option<&'a [u8]> {
    let (taken, after) = rest.split_at_checked(usize::try_from(len).ok()?)?;
    *rest = after;
    Some(taken)
}
