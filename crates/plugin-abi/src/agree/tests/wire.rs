//! Encodings of a hello that no protobuf library writes, and what they mean.
//! Each is here once, and `agree.vectors` has it as a hello of either side.
//!
//! What Go, C++, Java, upb (Python, Ruby, PHP and protobuf's own Rust library),
//! prost and buffa make of them was tried: they read everything in
//! [`means_the_same`] alike, and at least one refuses each of [`spoils`].

use super::Hello;

pub(super) const VARINT: u64 = 0;
pub(super) const FIXED64: u64 = 1;
pub(super) const BYTES: u64 = 2;
pub(super) const GROUP: u64 = 3;
pub(super) const GROUP_END: u64 = 4;
pub(super) const FIXED32: u64 = 5;

/// The highest number a field can have. It and the three below it are reserved
/// in the schema, so no later field of a hello takes one: the bytes made of
/// them here are in `agree.vectors` for good.
const LAST: u64 = (1 << 29) - 1;

/// `value` in `len` bytes, more than it needs where there are more. Whatever
/// does not fit into the last byte is lost.
fn padded(value: u64, len: usize) -> Vec<u8> {
    let byte = |at: usize| {
        let from = u32::try_from(7 * at).expect("a few bytes");
        value.checked_shr(from).unwrap_or(0).to_le_bytes()[0]
    };
    let more = (0..len - 1).map(|at| byte(at) | 0x80);
    more.chain([byte(len - 1) & 0x7f]).collect()
}

fn varint(value: u64) -> Vec<u8> {
    let bits = 64 - value.leading_zeros() as usize;
    padded(value, bits.div_ceil(7).max(1))
}

fn key(field: u64, wire: u64) -> Vec<u8> {
    varint(field << 3 | wire)
}

fn number(field: u64, value: u64) -> Vec<u8> {
    [key(field, VARINT), varint(value)].concat()
}

fn bytes(field: u64, value: &[u8]) -> Vec<u8> {
    [&key(field, BYTES)[..], &varint(value.len() as u64), value].concat()
}

/// A group with `inside` in it.
fn group(field: u64, inside: &[u8]) -> Vec<u8> {
    [&key(field, GROUP)[..], inside, &key(field, GROUP_END)].concat()
}

/// Groups in groups, `deep` of them.
fn groups(deep: usize) -> Vec<u8> {
    let inner = (1..deep).fold(vec![], |inside, _| group(1, &inside));
    group(LAST, &inner)
}

/// One field of each kind that no hello has.
pub(super) fn unknown_fields() -> Vec<u8> {
    [
        number(LAST - 3, 300),
        key(LAST - 2, FIXED64),
        vec![0xff; 8],
        bytes(LAST - 1, b"later"),
        key(LAST, FIXED32),
        vec![0xff; 4],
    ]
    .concat()
}

/// What to put before and behind the encoding of an ordinary hello from 1 to 1,
/// so that it stays one that says the same.
pub(super) fn means_the_same() -> Vec<(&'static str, [Vec<u8>; 2])> {
    let before = |bytes| [bytes, vec![]];
    let behind = |bytes| [vec![], bytes];
    let name = b"toaster";
    // The same number in the low 32 bits, and something above them.
    let one = |above: u64| above << 32 | 1;
    vec![
        ("`min` twice", before(number(1, 9))),
        ("`max` twice", before(number(2, 9))),
        ("`digests` twice", before(bytes(3, &[9; 3]))),
        (
            "`software` twice",
            behind([bytes(6, b"a"), bytes(6, b"b")].concat()),
        ),
        ("a `min` over 32 bits", behind(number(1, one(1)))),
        (
            "a `max` that takes all 64 bits",
            behind(number(2, one(0xffff_ffff))),
        ),
        (
            "a `max` in ten bytes where one is enough",
            behind([key(2, VARINT), padded(1, 10)].concat()),
        ),
        (
            "a key in five bytes where one is enough",
            behind([padded(4 << 3 | BYTES, 5), varint(7), name.to_vec()].concat()),
        ),
        (
            "a length in five bytes where one is enough",
            behind([key(4, BYTES), padded(7, 5), name.to_vec()].concat()),
        ),
        ("an empty group", behind(group(LAST, &[]))),
        (
            // What is in a group is no field of the hello.
            "a group with fields that a hello has",
            behind(group(
                LAST,
                &[
                    number(1, 9),
                    bytes(2, b"packed"),
                    bytes(4, &[0xff]),
                    unknown_fields(),
                    group(5, &number(3, 1)),
                ]
                .concat(),
            )),
        ),
        ("groups 100 deep", behind(groups(100))),
        (
            "text that is not UTF-8 in a field nobody knows",
            behind(bytes(LAST, &[0xff])),
        ),
    ]
}

/// What makes a hello one that cannot be decoded, wherever it is put.
pub(super) fn spoils() -> Vec<(&'static str, Vec<u8>)> {
    let group_with = |inside: &[u8]| group(LAST, inside);
    let ten = |last: u8| {
        let mut ten = padded(1, 10);
        ten[9] = last;
        ten
    };
    vec![
        // Another wire type than the field has.
        (
            "`min` in four bytes",
            [&key(1, FIXED32)[..], &[1, 0, 0, 0]].concat(),
        ),
        ("`max` packed", bytes(2, &[1])),
        (
            "`digests` as a number, not packed",
            [&key(3, FIXED64)[..], &[1; 8]].concat(),
        ),
        ("`provides` as a number", number(4, 1)),
        ("`needs` as a group", group(5, &bytes(1, b"driver"))),
        (
            "`software` in four bytes",
            [&key(6, FIXED32)[..], b"heph"].concat(),
        ),
        ("`refusal` as a number", number(7, 0)),
        // Numbers.
        (
            "a `max` in eleven bytes",
            [key(2, VARINT), padded(1, 11)].concat(),
        ),
        (
            "a number in eleven bytes that nobody knows",
            [key(LAST, VARINT), padded(1, 11)].concat(),
        ),
        ("a `max` over 64 bits", [key(2, VARINT), ten(0x02)].concat()),
        (
            "a number over 64 bits that nobody knows",
            [key(LAST, VARINT), ten(0x7f)].concat(),
        ),
        // Keys and lengths.
        (
            "a key in six bytes",
            [padded(4 << 3 | BYTES, 6), varint(1), b"a".to_vec()].concat(),
        ),
        (
            "a key over 32 bits",
            [
                padded(1 << 32 | 4 << 3 | BYTES, 5),
                varint(1),
                b"a".to_vec(),
            ]
            .concat(),
        ),
        (
            "a length in six bytes",
            [key(4, BYTES), padded(1, 6), b"a".to_vec()].concat(),
        ),
        (
            "a length over 32 bits",
            [key(4, BYTES), padded(1 << 32 | 1, 5), b"a".to_vec()].concat(),
        ),
        // Groups.
        ("a group without an end", key(LAST, GROUP)),
        (
            "a group with the end of another",
            [key(LAST, GROUP), key(LAST - 1, GROUP_END)].concat(),
        ),
        (
            "the end of a group that did not start",
            key(LAST, GROUP_END),
        ),
        ("groups 101 deep", groups(101)),
        ("field 0 in a group", group_with(&number(0, 1))),
        ("wire type 6 in a group", group_with(&key(1, 6))),
        // Keys that are none.
        ("field 0 as a number", number(0, 1)),
        ("field 0 as bytes", bytes(0, b"")),
        ("a zero byte", vec![0]),
        ("wire type 6", key(LAST, 6)),
        ("wire type 7", key(LAST, 7)),
        // Text.
        ("`software` that is not UTF-8", bytes(6, &[0xff])),
        ("half a surrogate pair", bytes(6, &[0xed, 0xa0, 0x80])),
        ("a NUL in two bytes", bytes(6, &[0xc0, 0x80])),
        (
            "a character above 10FFFF",
            bytes(7, &[0xf4, 0x90, 0x80, 0x80]),
        ),
        ("a character cut short", bytes(7, &[b'a', 0xc3])),
        (
            "`software` that is not UTF-8, and then one that is",
            [bytes(6, &[0xff]), bytes(6, b"a")].concat(),
        ),
        ("a name that is not UTF-8 in `provides`", bytes(4, &[0xff])),
        ("a name that is not UTF-8 in `needs`", bytes(5, &[0xff])),
    ]
}

#[test]
fn a_hello_comes_back_as_it_was_sent() {
    let full = Hello {
        min: 1,
        max: u32::MAX,
        digests: vec![0, 0xff],
        provides: super::names(&["b", "a"]),
        needs: super::names(&["", "é"]),
        software: "x".repeat(300),
        refusal: "no".into(),
    };
    for hello in [Hello::default(), full] {
        assert_eq!(Hello::decode(&hello.encode()), Ok(hello));
    }
    // By hand: `min` 1, `max` 300, one byte of digests, a name in each list.
    let hello = Hello {
        min: 1,
        max: 300,
        digests: vec![9],
        provides: super::names(&["a"]),
        needs: super::names(&["b"]),
        software: "s".into(),
        refusal: "r".into(),
    };
    let encoded = "080110ac021a01092201612a01623201733a0172";
    assert_eq!(hex::encode(hello.encode()), encoded);
}
