//! `crates/plugin-abi/protocol/marks.txt` against the real schema.

use protogen::{Marks, PACKAGE, Protocol, check, descriptor, digest};
use std::collections::BTreeMap;
use std::path::Path;

const MARKS: &str = include_str!("../../../crates/plugin-abi/protocol/marks.txt");

fn schema() -> Protocol {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let set = descriptor::build(&root, Path::new("proto/protocol")).expect("the schema compiles");
    Protocol::read(&set, PACKAGE).expect("the schema reads")
}

/// The file with one piece changed, which has to be there exactly once.
fn with(old: &str, new: &str) -> String {
    assert_eq!(MARKS.matches(old).count(), 1, "`{old}` is there once");
    MARKS.replace(old, new)
}

fn against(protocol: &Protocol, marks: &str) -> anyhow::Result<()> {
    Ok(check::marks(protocol, &Marks::parse(marks)?)?)
}

/// Every message is in one list and every field of a target's identity has one mark. Each way to get
/// that wrong is refused on the real files.
#[test]
fn cover_the_schema() {
    let protocol = schema();
    against(&protocol, MARKS).expect("protocol/marks.txt fits the schema");

    let cases = [
        (
            "\nkeyed Input.origin_id\n",
            "\n",
            "field Input.origin_id: is of a message with a target's identity, and is neither",
        ),
        (
            "\nnot_keyed Input.tool_hint\n",
            "\nnot_keyed Input.source_map\nnot_keyed Input.tool_hint\n",
            "field Input.source_map: is marked both",
        ),
        (
            "\nkeyed Input.origin_id\n",
            "\nkeyed Input.origin\nkeyed Input.origin_id\n",
            "the mark on Input.origin: there is no such field",
        ),
        (
            "\ndisplay_only TargetDoc\n",
            "\n",
            "field TargetDoc.text: is of a message with a target's identity, and is neither",
        ),
        (
            "\ndisplay_only TimedOut\n",
            "\n",
            "message TimedOut: is neither part of a target's identity",
        ),
        (
            "\nrun_sees TargetDef.raw_def TargetDef.def_hash is keyed, and the driver has to cover in it what counts\n",
            "\nrun_sees TargetDef.raw_def\n",
            "needs its reason",
        ),
    ];
    for (old, new, says) in cases {
        let err =
            against(&protocol, &with(old, new)).expect_err("a file that does not fit was accepted");
        assert!(
            format!("{err:#}").contains(says),
            "expected `{says}` in:\n{err:#}"
        );
    }
}

/// Marks can change after a number is merged: plugins built before notice nothing.
#[test]
fn are_not_in_the_digest() {
    let changed = with(
        "\nrun_sees Entrypoint.workdir heph never caches an entrypoint\n",
        "\n",
    );
    let lines = |marks: &str| {
        let protocol = schema();
        against(&protocol, marks).expect("the marks fit");
        digest::lines(&protocol, &BTreeMap::new(), 1)
    };
    assert_eq!(lines(&changed), lines(MARKS));
}

/// Each field that crosses from `driver.parse` to the end of a run has a mark that says whether a run
/// can tell that it is there. Without this, a field added later could be left out for an older peer
/// and nobody would notice. A message that carries a target's identity, or is only shown, has marks
/// of its own.
#[test]
fn say_what_a_run_sees() {
    let protocol = schema();
    let marks = Marks::parse(MARKS).expect("the marks read");
    let ops = [
        "driver.parse",
        "driver.apply_transitive",
        "driver.run",
        "runner.prepare",
        "run.prepare_exec",
        "run.next_input",
        "heph.asset",
    ];
    // These hold a def, which has marks of its own, or name an asset of the manifest.
    let asked = ["ParseReply", "ApplyTransitiveReply", "AssetRequest"];
    let mut todo: Vec<&str> = protocol
        .ops
        .values()
        .filter(|op| ops.contains(&op.full_name().as_str()))
        .flat_map(|op| [&op.request, &op.reply])
        .filter_map(|payload| payload.message())
        .filter(|name| !asked.contains(name))
        .collect();
    assert_eq!(todo.len(), 2 * ops.len() - asked.len(), "every op is there");
    let mut seen = std::collections::BTreeSet::new();
    let mut silent = Vec::new();
    while let Some(name) = todo.pop() {
        if !marks.no_key.contains_key(name) || !seen.insert(name) {
            continue;
        }
        for field in &protocol.messages.get(name).expect("a message").fields {
            let key = format!("{name}.{}", field.name);
            if !marks.run_sees.contains_key(&key) && !marks.run_unseen.contains_key(&key) {
                silent.push(key);
            }
            todo.extend(field.ty.message());
            todo.extend(field.records.as_deref());
        }
    }
    assert_eq!(silent, Vec::<String>::new());
}
