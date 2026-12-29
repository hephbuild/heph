use super::*;
use crate::protocol::pb;
use buffa::Message as _;

/// The table as text, so that no change to a number, or to who holds it, goes unseen. A line changes
/// only as its `later` allows; a line that goes, or a new one that heph refuses over, is a break.
/// The failure prints the new text as `left`.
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
    assert_eq!(text, include_str!("../../protocol.limits"));
}

macro_rules! protos {
    ($($file:literal),* $(,)?) => {
        &[$(($file, include_str!(concat!("../../../../proto/protocol/", $file)))),*]
    };
}

const PROTOS: &[(&str, &str)] = protos![
    "artifact.proto",
    "attached.proto",
    "backend.proto",
    "cancel.proto",
    "common.proto",
    "credential.proto",
    "def.proto",
    "driver.proto",
    "error.proto",
    "event.proto",
    "executor.proto",
    "features.proto",
    "function.proto",
    "hello.proto",
    "heph.proto",
    "hook.proto",
    "options.proto",
    "plugin.proto",
    "provider.proto",
    "records.proto",
    "run.proto",
    "runner.proto",
    "spec.proto",
    "value.proto",
];

/// What reads like a limit and is none that anyone could move.
const NO_LIMIT: &[(&str, &str)] = &[
    // How protobuf writes a number.
    (
        "hello.proto",
        "A varint is at most 10 bytes long and has at most 64 bits*",
    ),
    ("hello.proto", "varints of at most 5 bytes* and 32 bits*"),
    // Rules of the hello's own for what it skips.
    ("hello.proto", "Groups are at most 100 deep*"),
    // Sizes, not limits.
    ("hello.proto", "The first 16 bytes of the SHA-256"),
    ("plugin.proto", "16 bytes, made as `hello.proto` says"),
    ("heph.proto", "Of its content: 32 bytes"),
];

/// The comments of a file, each as one line of words. Comments that a line of code separates stay
/// apart.
fn comments(proto: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for line in proto.lines() {
        match line.trim().strip_prefix("//") {
            Some(text) => {
                let last = out.last_mut().expect("never empty");
                for word in text.split_whitespace() {
                    if !last.is_empty() {
                        last.push(' ');
                    }
                    last.push_str(word);
                }
            }
            None => out.push(String::new()),
        }
    }
    out.retain(|comment| !comment.is_empty());
    out
}

/// Where a comment gives a number that reads like a limit.
fn numbers(comment: &str) -> Vec<String> {
    let words: Vec<&str> = comment.split(' ').collect();
    let mut out = Vec::new();
    for (i, word) in words.iter().enumerate() {
        let bare = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let digits = !bare.is_empty() && bare.chars().all(|c| c.is_ascii_digit() || c == ',');
        let at = |n: usize| {
            words
                .get(n)
                .map_or("", |w| w.trim_matches([',', '.', ':', ';', '*']))
        };
        let before = |n: usize| i.checked_sub(n).map_or("", at);
        let is_limit = matches!(
            (before(2), before(1)),
            ("at" | "At", "most") | ("more" | "longer", "than")
        ) || matches!((at(i + 1), at(i + 2)), ("at", "most"))
            || matches!(
                at(i + 1),
                "KiB" | "MiB" | "GiB" | "bytes" | "deep" | "characters" | "over"
            );
        // `{1,64}` of a pattern, but not `{0,1}` or `{40}`.
        let of_pattern = word
            .rsplit_once('{')
            .and_then(|(_, rest)| rest.split_once('}'))
            .and_then(|(range, _)| range.split_once(','))
            .is_some_and(|(_, max)| max.parse::<u32>().is_ok_and(|max| max > 1));
        if (digits && is_limit) || of_pattern {
            out.push(format!("{} {word} {}", before(1), at(i + 1)));
        }
    }
    out
}

/// The words of each limit are in the schema's comments, and the comments give no limit that the
/// table lacks.
#[test]
fn comments_and_table_agree() {
    let on_disk: std::collections::BTreeSet<_> =
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../proto/protocol"))
            .expect("proto/protocol")
            .map(|e| {
                e.expect("an entry")
                    .file_name()
                    .into_string()
                    .expect("UTF-8")
            })
            .collect();
    let read: std::collections::BTreeSet<_> =
        PROTOS.iter().map(|(file, _)| (*file).to_owned()).collect();
    assert_eq!(read, on_disk, "PROTOS has every file");

    let said = LIMITS.iter().flat_map(|limit| limit.said);
    let known: Vec<_> = said.chain(NO_LIMIT).collect();
    let mut problems = Vec::new();
    for (file, words) in &known {
        let proto = PROTOS.iter().find(|(name, _)| name == file);
        let proto = proto.unwrap_or_else(|| panic!("{file} is no file")).1;
        if !comments(proto).iter().any(|c| c.contains(words)) {
            problems.push(format!("{file} does not say \"{words}\""));
        }
    }
    for (file, proto) in PROTOS {
        for comment in comments(proto) {
            let mut rest = comment.clone();
            for (_, words) in known.iter().filter(|(name, _)| name == file) {
                rest = rest.replace(words, "…");
            }
            for number in numbers(&rest) {
                problems.push(format!("{file}: \"{number}\" is in no row, in: {comment}"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The number in a limit's words is the table's.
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
                forms.iter().any(|form| words.contains(form)),
                "{}: {file} says \"{words}\", the table {v}",
                limit.name
            );
        }
    }
}

/// `depth` lists in one another, or maps.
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

/// heph's own code has these numbers too: they are the same.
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
