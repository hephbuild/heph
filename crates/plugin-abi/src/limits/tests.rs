//! Checks the table against `protocol/limits.txt`, the comments of `proto/protocol`, the decoder and
//! heph's own numbers.

use super::*;
use crate::protocol::pb;
use buffa::Message as _;

/// The table as text, so that a reviewer sees every change to a number, or to who holds it. A line
/// changes only as its `later` allows. To remove a line, or to add one over which heph refuses, breaks
/// the protocol. The failure prints the new text as `left`.
#[test]
fn limits_golden() {
    let text: String = LIMITS
        .iter()
        .map(|l| {
            format!(
                "{} {} unit={:?} receiver={:?} over={:?} later={:?}\n",
                l.name, l.value, l.unit, l.receiver, l.over, l.later
            )
        })
        .collect();
    assert_eq!(text, include_str!("../../protocol/limits.txt"));
}

/// The comments of a file of `proto/protocol` as one line of words, however they are wrapped.
fn comments(file: &str) -> String {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../proto/protocol");
    let proto = std::fs::read_to_string(format!("{dir}/{file}"))
        .unwrap_or_else(|e| panic!("read {file}: {e}"));
    let lines = proto.lines().filter_map(|l| l.trim().strip_prefix("//"));
    let words: Vec<&str> = lines.flat_map(str::split_whitespace).collect();
    words.join(" ")
}

/// A plugin author reads a limit in the comments. So the comments must have the words that the table
/// gives for it, and those words must have the table's number.
#[test]
fn comments_have_the_values() {
    for limit in LIMITS {
        let v = limit.value;
        let mut forms = vec![
            v.to_string(),
            format!("{{0,{}}}", v - 1),
            format!("{{1,{v}}}"),
        ];
        if v.is_multiple_of(MIB) {
            forms.push(format!("{} MiB", v / MIB));
        } else if v.is_multiple_of(KIB) {
            forms.push(format!("{} KiB", v / KIB));
        }
        if v == 1 << 20 {
            forms.push("1,048,576".to_owned());
        }
        for (file, words) in limit.said {
            assert!(
                comments(file).contains(words),
                "{}: {file} does not say \"{words}\"",
                limit.name
            );
            assert!(
                forms.iter().any(|form| words.contains(form)),
                "{}: {file} says \"{words}\", the table {v}",
                limit.name
            );
        }
    }
}

/// `depth` lists, or maps, nested in one another.
fn nested(depth: usize, list: bool) -> pb::Value {
    let mut value = pb::Value::default();
    for _ in 0..depth {
        let kind = if list {
            pb::value::Kind::ListVal(Box::new(pb::ListValue {
                items: vec![value],
                ..Default::default()
            }))
        } else {
            pb::value::Kind::MapVal(Box::new(pb::MapValue {
                entries: [("k".to_owned(), value)].into_iter().collect(),
                ..Default::default()
            }))
        };
        value = pb::Value {
            kind: Some(kind),
            ..Default::default()
        };
    }
    value
}

/// A list and a map are two levels each: the value, and what is in it.
#[test]
fn decode_options_hold_the_depth() {
    for list in [true, false] {
        let decodes = |depth| {
            let bytes = nested(depth, list).encode_to_vec();
            decode_options()
                .decode_from_slice::<pb::Value>(&bytes)
                .is_ok()
        };
        assert!(decodes(MESSAGE_MAX_DEPTH / 2), "list: {list}");
        assert!(!decodes(MESSAGE_MAX_DEPTH / 2 + 1), "list: {list}");
    }
}

/// `buffa`'s default budget for repeated elements refuses this one.
#[test]
fn decode_options_take_a_def_with_many_inputs() {
    let def = pb::TargetDef {
        inputs: vec![pb::Input::default(); 200_000],
        ..Default::default()
    };
    let bytes = def.encode_to_vec();
    pb::TargetDef::decode_from_slice(&bytes).expect_err("over buffa's default");
    let back: pb::TargetDef = decode_options().decode_from_slice(&bytes).expect("decode");
    assert_eq!(back.inputs.len(), 200_000);
}

/// heph's own code has these numbers too, and they must be the same.
#[test]
fn heph_holds_the_same_numbers() {
    use hcore::{capacity, diagnostic};
    use hmodel::{endpoint, htaddr, htmatcher};
    use hplugin::{credential, driver};
    for (ours, theirs) in [
        (RESOURCE_POOLS_MAX, driver::Resources::MAX_POOLS),
        (RESOURCE_POOL_NAME_MAX_BYTES, capacity::MAX_POOL_NAME_LEN),
        (HOST_PATHS_MAX, driver::MAX_HOST_PATHS),
        (LISTED_DRIVER_MAX_BYTES, htmatcher::MAX_LISTED_DRIVER_LEN),
        (PARAMS_MAX, htaddr::MAX_PARAMS),
        (PARAM_NAME_MAX_BYTES, htaddr::MAX_PARAM_NAME_LEN),
        (PARAM_VALUE_MAX_BYTES, htaddr::MAX_PARAM_VALUE_LEN),
        (ATTACH_ENTRIES_MAX, hattach::MAX_ATTACH_ENTRIES),
        (ATTACH_PATTERN_MAX_BYTES, hattach::MAX_PATTERN_LEN),
        (ENDPOINTS_MAX, hattach::MAX_ENDPOINTS),
        (ENDPOINT_NAME_MAX_BYTES, endpoint::MAX_ENDPOINT_NAME_LEN),
        (ENDPOINT_PROTOCOL_MAX_BYTES, hattach::MAX_PROTOCOL_LEN),
        (DOC_MAX_BYTES, hattach::MAX_DOC_BYTES),
        (DOC_TITLE_MAX_CHARS, hattach::MAX_TITLE_CHARS),
        (RENDERED_MAX_BYTES, credential::RENDERED_MAX_BYTES),
        (LISTENER_BODY_MAX_BYTES, credential::LISTENER_BODY_MAX_BYTES),
        (HELPER_INPUT_MAX_BYTES, credential::HELPER_STDIN_MAX),
        (
            CREDENTIAL_OPERATION_MAX_BYTES,
            credential::HELPER_OPERATION_MAX,
        ),
        (CREDENTIAL_ANSWER_MAX_BYTES, credential::HELPER_ANSWER_MAX),
        (CREDENTIAL_ENV_MAX_BYTES, driver::CREDENTIAL_ENV_MAX_BYTES),
        (ERROR_FRAMES_MAX, crate::chain::CHAIN_FRAMES_CAP),
        (ERROR_TEXT_MAX_BYTES, crate::chain::CHAIN_BYTES_CAP),
        (DIAGNOSTIC_MESSAGE_MAX_BYTES, diagnostic::MESSAGE_CAP),
        (DIAGNOSTIC_HINTS_MAX, diagnostic::HINTS_CAP),
        (DIAGNOSTIC_HINT_MAX_BYTES, diagnostic::HINT_CAP),
        (DIAGNOSTIC_SNIPPET_LINES_MAX, diagnostic::SNIPPET_LINES_CAP),
        (
            DIAGNOSTIC_SNIPPET_LINE_MAX_CHARS,
            diagnostic::SNIPPET_LINE_CAP,
        ),
        (DIAGNOSTIC_FILE_MAX_BYTES, diagnostic::FILE_CAP),
    ] {
        let name = LIMITS.iter().find(|l| l.value == ours).map(|l| l.name);
        assert_eq!(ours, theirs, "around {name:?}");
    }
}
