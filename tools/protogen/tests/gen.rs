//! Generation refuses each thing a developer can forget. Every case is the toy protocol, which is
//! good, with one piece changed.

mod common;

use common::{TOY, compile, read, with};
use protogen::tree::{self, Tree};
use protogen::{Marks, Protocol, check};

type Changes<'a> = &'a [(&'a str, &'a str)];

const MARKS: &str = include_str!("toy/toy.marks");

/// Every check that generation runs before the ledger's.
fn load(schema: &str, marks: &str) -> anyhow::Result<Protocol> {
    let protocol = read(schema)?;
    check::schema(&protocol)?;
    check::marks(&protocol, &Marks::parse(marks)?)?;
    Ok(protocol)
}

/// The changed schema or marks have to fail with `says` in the message.
#[track_caller]
fn refused(schema: Changes, marks: Changes, says: &str) {
    let result = load(&with(TOY, schema), &with(MARKS, marks));
    let err = format!("{:#}", result.expect_err("generation accepted it"));
    assert!(err.contains(says), "expected `{says}` in:\n{err}");
}

macro_rules! refuses {
    ($($name:ident: $schema:expr, $marks:expr, $says:expr;)*) => {
        $(#[test] fn $name() { refused(&$schema, &$marks, $says); })*
    };
}

const TIMEOUT: &str = "[(heph.feature) = \"target.timeout\"]";
const NOTE: &str = "[(heph.feature) = \"def.note\"]";
const NOTE_MEANING: &str = "drop { old_meaning: \"no note was shown\" }";
const PARSE: &str = "{ id: 2 kind: START feature: \"driver\" }";
const PREFLIGHT: &str = "{ id: 6 kind: START feature: \"driver.preflight\" }";
const LOG: &str = "{ id: 4 kind: ONEWAY }";
const LOG_OP: &str =
    "rpc Log(LogRequest) returns (heph.None) { option (heph.op) = { id: 4 kind: ONEWAY }; }";
const STDOUT: &str = "{ id: 5 kind: START }";
const PREFLIGHT_FEATURE: &str =
    "side: PLUGIN scope: COMPONENT absent { default { reply: \"{\\\"done\\\": true}\" } }";
const MARKER: &str = "side: PLUGIN absent { marker {} }";
/// A field that heph sends with a run, left out for a plugin that does not know it.
const CWD: (&str, &str) = (
    "string entries_file = 2 [(heph.records) = \"Entry\"];",
    "string entries_file = 2 [(heph.records) = \"Entry\"];\n  string cwd = 3 [(heph.feature) = \"def.note\"];",
);
/// A value that is left out with the arm that holds it.
const BLUE: (&str, &str) = (
    "COLOUR_RED = 1;",
    "COLOUR_RED = 1;\n  COLOUR_BLUE = 2 [(heph.value_feature) = \"def.note\"];",
);
/// Something a plugin asks heph, with an answer of its own where heph does not serve it.
const ASK: [(&str, &str); 2] = [
    (
        "option (heph.unused_op) = 3;",
        "option (heph.declare) = { name: \"heph.ask\" since: 8 side: HEPH absent { default { reply: \"{\\\"done\\\": false}\" } } effect: \"nothing is asked\" };\noption (heph.unused_op) = 3;",
    ),
    (
        "id: 4 kind: ONEWAY }; }",
        "id: 4 kind: ONEWAY }; }\n  rpc Ask(PreflightRequest) returns (PreflightReply) { option (heph.op) = { id: 7 kind: START feature: \"heph.ask\" }; }",
    ),
];
const SEEN: &str = "run_sees Def.pty the driver's def hash holds it\n";

#[test]
fn accepts_the_toy() {
    let toy = load(TOY, MARKS).expect("the toy protocol is good");
    assert_eq!(toy.top, 7);
    let def = toy.messages.get("Def").expect("Def");
    let pty = &def.field("pty").expect("pty").life;
    assert!(pty.live_at(4) && !pty.live_at(5));
    // What a message holds arrives with the element that carries it.
    assert_eq!(toy.messages.get("Terminal").map(|m| m.since), Some(5));
    assert_eq!(toy.messages.get("PreflightReply").map(|m| m.since), Some(2));
}

#[test]
fn a_reshape_inherits_the_feature() {
    let schema = with(
        TOY,
        &[
            (
                "bool pty = 3 [(heph.until) = 5];",
                "bool pty = 3 [(heph.feature) = \"run.attached\", (heph.until) = 5];",
            ),
            (
                "option (heph.unused_op) = 3;",
                "option (heph.unused_op) = 3;\noption (heph.declare) = { name: \"run.attached\" since: 1 side: HEPH absent { refuse {} } effect: \"no terminal\" };",
            ),
        ],
    );
    let toy = load(&schema, MARKS).expect("good");
    let terminal = toy
        .messages
        .get("Def")
        .and_then(|d| d.field("terminal"))
        .expect("terminal");
    assert_eq!(terminal.life.feature.as_deref(), Some("run.attached"));
}

/// The schema itself is good: only the newest shapes have no form for it.
#[test]
fn a_oneof_keeps_an_arm() {
    let schema = with(
        TOY,
        &[(
            "bool pty = 3 [(heph.until) = 5];",
            "oneof tty { bool pty = 3 [(heph.until) = 5]; }",
        )],
    );
    let toy = load(&schema, MARKS).expect("good");
    let set = compile(&schema).expect("compiles");
    let of = |tree| tree::generate(&set, "heph.toy", &toy, tree);
    of(Tree::Wire).expect("the arm is there in the shapes of every number");
    let err = format!("{:#}", of(Tree::Pb).expect_err("no arm is left"));
    let says = "Def: no arm of tty is left at the newest number";
    assert!(err.contains(says), "expected `{says}` in:\n{err}");
}

/// A replaced value changes each message with a field of its enum. Apart from that, only a field that
/// was retired, or that took the place of another, changes a message. A field that a feature added
/// does not, and `Def` has some.
#[test]
fn a_value_changes_the_messages_that_hold_it() {
    let red = "COLOUR_RED = 1";
    let changed =
        format!("{red} [(heph.value_until) = 5];\n  COLOUR_CRIMSON = 9 [(heph.value_since) = 5]");
    let toy = load(&with(TOY, &[(red, &changed)]), MARKS).expect("good");
    let holds = |m: &&protogen::model::Message| {
        let mut enums = m.fields.iter().filter_map(|f| f.ty.enumeration());
        enums.any(|name| name == "Colour")
    };
    let holders = toy.messages.values().filter(holds).count();
    assert!(holders > 0);
    let (_, text) = protogen::reshape::generate(&toy);
    let methods = |text: &str| text.matches("    fn up_").count();
    assert_eq!(text.matches("trait Reshape").count(), 1);
    assert_eq!(methods(&text), holders + 1, "{text}");
    assert!(text.contains("fn up_def("), "{text}");
    let loses =
        "/// - It loses the value `COLOUR_RED`.\n    /// - It gets the value `COLOUR_CRIMSON`.";
    assert_eq!(text.matches(loses).count(), holders, "{text}");
}

/// What a relay carries is heph's to know, and heph sends the request of an op toward a plugin.
#[test]
fn a_link_feature_of_the_plugin_may_mark_an_op() {
    let schema = with(
        TOY,
        &[(
            "scope: COMPONENT absent",
            "scope: COMPONENT link: true absent",
        )],
    );
    load(&schema, MARKS).expect("good");
}

#[test]
fn comments_become_docs() {
    let schema = with(
        TOY,
        &[
            ("service Heph {", "// What a plugin asks.\nservice Heph {"),
            (
                "  rpc Log(",
                "  // Prints a line.\n  //\n  // Once.\n  rpc Log(",
            ),
        ],
    );
    let toy = load(&schema, MARKS).expect("good");
    let object = toy.objects.get("heph").expect("the object");
    assert_eq!(object.doc, "What a plugin asks.");
    let doc = |id| toy.ops.get(&id).map(|op| op.doc.as_str());
    assert_eq!(
        (doc(4), doc(2)),
        (Some("Prints a line.\n\nOnce."), Some(""))
    );
}

/// A later reason for a cancel is left out for a peer that does not know it, and the cancel goes.
#[test]
fn a_cancel_reason_can_be_added() {
    let reason = "WHY_ASKED = 1;\n  WHY_IDLE = 2 [(heph.value_feature) = \"def.note\"];";
    let schema = with(TOY, &[("WHY_ASKED = 1;", reason)]);
    let toy = load(&schema, MARKS).expect("good");
    assert_eq!(toy.cancel().map(|m| m.name.as_str()), Some("Stop"));
}

/// What no run can tell apart may be left out, or answered with something else.
#[test]
fn what_no_run_sees_may_be_absent() {
    let [declare, ask] = ASK;
    let schema = with(TOY, &[CWD, BLUE, declare, ask]);
    let unseen = "run_unseen Def.note a note is only shown\n\
                  run_unseen ParseRequest.cwd a reason\n\
                  run_unseen PreflightReply.done a reason\n\
                  run_unseen Shape.colour a reason\n";
    let marks = with(
        MARKS,
        &[("run_unseen Def.note a note is only shown\n", unseen)],
    );
    load(&schema, &marks).expect("good");
}

/// The generator learns which fields to keep out of debug output, and no digest moves for it.
#[test]
fn a_secret_is_in_the_model_and_not_in_the_digest() {
    let labels = "map<string, string> labels = 2;";
    let marked = "map<string, string> labels = 2 [(heph.secret) = true];";
    let toy = load(TOY, MARKS).expect("good");
    let secret = load(&with(TOY, &[(labels, marked)]), MARKS).expect("good");
    let is_secret = |p: &Protocol| p.messages.get("Def")?.field("labels").map(|f| f.secret);
    assert_eq!(is_secret(&toy), Some(false));
    assert_eq!(is_secret(&secret), Some(true));
    let lines = |p: &Protocol, n| protogen::digest::lines(p, &Default::default(), n);
    for number in 1..=toy.top {
        assert_eq!(lines(&toy, number), lines(&secret, number));
    }
}

refuses! {
    // Features.
    refuses_feature_without_side: [("since: 3 side: HEPH", "since: 3")], [], "has no `side`";
    refuses_feature_without_fallback: [("side: HEPH absent { refuse {} }", "side: HEPH")], [], "has no `absent`";
    refuses_feature_without_effect: [("effect: \"a target cannot set a timeout\"", "")], [], "has no `effect`";
    refuses_feature_without_number: [("since: 3 ", "")], [], "has no `since`";
    refuses_bad_feature_name: [("name: \"stage.links\"", "name: \"stage.Links\"")], [], "a name is at most 64 bytes";
    refuses_feature_declared_twice: [("name: \"stage.links\"", "name: \"def.note\"")], [], "is declared twice";
    refuses_unknown_feature: [(TIMEOUT, "[(heph.feature) = \"target.timeouts\"]")], [], "no feature is called `target.timeouts`";
    refuses_feature_without_element: [(MARKER, "side: PLUGIN absent { refuse {} }")], [], "has no element";
    refuses_marker_with_element: [("absent { refuse {} }", "absent { marker {} }")], [], "nothing in the schema may carry it";
    refuses_marker_with_link: [(MARKER, "side: PLUGIN link: true absent { marker {} }")], [], "a convention never depends on the link";
    refuses_component_scope_of_heph: [("since: 3 side: HEPH", "since: 3 side: HEPH scope: COMPONENT")], [], "heph has no components";
    refuses_component_scope_of_no_kind: [
        (PREFLIGHT_FEATURE, "side: PLUGIN scope: COMPONENT absent { refuse {} }"),
        (PREFLIGHT, "{ id: 6 kind: START feature: \"driver\" }"),
        ("string text = 1;", "string text = 1;\n  string more = 3 [(heph.feature) = \"driver.preflight\"];"),
    ], [], "belong to one kind of component, not to []";
    refuses_ability_of_two_kinds: [
        (PREFLIGHT_FEATURE, "side: PLUGIN scope: COMPONENT absent { refuse {} }"),
        ("name: \"driver\" since: 1", "name: \"hook\" since: 1 side: PLUGIN absent { drop {} } effect: \"no hooks\" };\noption (heph.declare) = { name: \"driver\" since: 1"),
        ("DriverDecl driver = 2", "PreflightReply hook = 3 [(heph.feature) = \"hook\"];\n    DriverDecl driver = 2"),
        ("service Heph {", "service Hook {\n  option (heph.object) = { name: \"hook\" exported_by: PLUGIN kind: \"hook\" component: true };\n  rpc Close(PreflightRequest) returns (PreflightReply) { option (heph.op) = { id: 7 kind: START feature: \"driver.preflight\" }; }\n}\nservice Heph {"),
    ], [], "belong to one kind of component, not to [driver, hook]";
    refuses_ability_without_an_op: [(MARKER, "side: PLUGIN scope: COMPONENT absent { marker {} }")], [], "feature stage.links: has the scope `component` and no op";
    refuses_ability_op_beside_the_component: [
        (PREFLIGHT_FEATURE, "side: PLUGIN scope: COMPONENT absent { refuse {} }"),
        ("service Heph {", "service Pages {\n  option (heph.object) = { name: \"pages\" exported_by: PLUGIN kind: \"driver\" };\n  rpc Close(PreflightRequest) returns (PreflightReply) { option (heph.op) = { id: 7 kind: START feature: \"driver.preflight\" }; }\n}\nservice Heph {"),
    ], [], "op pages.close: belongs to the ability `driver.preflight`, so it has to be on the component itself, not on `pages`";
    refuses_two_features_on_one_number: [("name: \"stage.links\" since: 6", "name: \"stage.links\" since: 4")], [], "each number adds one feature";
    refuses_skipped_number: [("name: \"log.colour\" since: 7", "name: \"log.colour\" since: 8")], [], "number 7: adds and retires nothing";
    refuses_default_that_is_no_reply: [("\\\"done\\\"", "\\\"finished\\\"")], [], "its `default` reply is no PreflightReply";
    refuses_default_for_two_ops: [("service Driver {", "service Driver {\n  rpc Again(PreflightRequest) returns (PreflightReply) { option (heph.op) = { id: 7 kind: START feature: \"driver.preflight\" }; }")], [], "feature driver.preflight: has a `default` reply, so it has to have exactly one op";

    // What came when.
    refuses_since_without_until_beside_it: [("terminal = 6 [(heph.since) = 5]", "terminal = 6 [(heph.since) = 4]")], [], "nothing beside it in Def is retired by 4";
    refuses_since_beside_two_features: [("map<string, string> labels = 2;", "map<string, string> labels = 2;\n  bool old = 7 [(heph.feature) = \"target.timeout\", (heph.until) = 5];")], [("not_keyed Def.pty", "not_keyed Def.old\nnot_keyed Def.pty")], "elements of two features";
    refuses_feature_and_since_together: [(TIMEOUT, "[(heph.feature) = \"target.timeout\", (heph.since) = 3]")], [], "has both a feature and `since`";
    refuses_until_before_since: [("terminal = 6 [(heph.since) = 5]", "terminal = 6 [(heph.since) = 5, (heph.until) = 5]")], [], "is retired by the number that adds it";

    // Fallbacks on the wrong element.
    refuses_default_on_a_field: [("string addr = 1;", "string addr = 1;\n  bool dry = 2 [(heph.feature) = \"driver.preflight\"];")], [], "which only an op has";
    refuses_drop_on_an_op: [(PREFLIGHT_FEATURE, "side: PLUGIN scope: COMPONENT absent { drop {} }")], [], "an op takes `default` or `refuse`";
    refuses_drop_on_an_enum_value: [("COLOUR_RED = 1;", "COLOUR_RED = 1;\n  COLOUR_BLUE = 2 [(heph.value_feature) = \"def.note\"];"), ("map<string, string> labels = 2;", "Colour labels = 2;")], [], "value COLOUR_BLUE: has `drop`, but Def.labels holds it";
    refuses_drop_on_an_arm: [("string note = 5", "oneof extra { string note = 5"), (NOTE, "[(heph.feature) = \"def.note\"]; }")], [], "a oneof's arm with `drop`";
    refuses_drop_in_a_list_without_old_meaning: [(NOTE_MEANING, "drop {}"), ("Def def = 1;", "repeated Def def = 1;")], [], "sits in a list or a map";
    refuses_drop_in_an_identity_without_old_meaning: [(NOTE_MEANING, "drop {}")], [], "is dropped from a message with a target's identity";
    refuses_drop_on_a_keyed_field: [], [("not_keyed Def.note\n", ""), ("keyed Def.timeout_ms", "keyed Def.note\nkeyed Def.timeout_ms")], "is `keyed`, so `def.note` cannot be `drop`";
    refuses_drop_on_a_run_sees_field: [], [("run_sees Def.pty", "run_sees Def.note a reason\nrun_sees Def.pty")], "changes what a run sees";
    refuses_drop_on_a_run_sees_field_of_a_no_key_message: [CWD], [(SEEN, "run_sees Def.pty the driver's def hash holds it\nrun_sees ParseRequest.cwd no key covers it\n")], "field ParseRequest.cwd: changes what a run sees, so `def.note` cannot be `drop`";
    refuses_drop_in_a_no_key_message_that_does_not_say_what_a_run_sees: [CWD], [], "field ParseRequest.cwd: is left out by `def.note` where it is off, and is neither `run_sees` nor `run_unseen`";
    refuses_drop_in_an_identity_that_does_not_say_what_a_run_sees: [], [("run_unseen Def.note", "run_unseen Def.labels")], "field Def.note: is left out by `def.note` where it is off, and is neither";
    refuses_drop_on_an_enum_value_that_does_not_say_what_a_run_sees: [BLUE], [], "field Shape.colour: is left out by `def.note`";
    refuses_drop_on_an_enum_value_that_a_run_sees: [BLUE], [(SEEN, "run_sees Def.pty the driver's def hash holds it\nrun_sees Shape.colour no key covers it\n")], "field Shape.colour: changes what a run sees, so `def.note` cannot be `drop`";
    refuses_default_of_heph_that_does_not_say_what_a_run_sees: ASK, [], "op heph.ask: has the `default` reply of `heph.ask` where that is off, and PreflightReply.done is neither `run_sees` nor `run_unseen`";
    refuses_default_of_heph_that_a_run_sees: ASK, [(SEEN, "run_sees Def.pty the driver's def hash holds it\nrun_sees PreflightReply.done no key covers it\n")], "op heph.ask: answers a run with PreflightReply.done, which changes what it sees, so `heph.ask` cannot be `default`";
    refuses_until_on_a_keyed_field: [], [("not_keyed Def.pty\n", ""), ("run_sees Def.pty the driver's def hash holds it\n", ""), ("keyed Def.timeout_ms", "keyed Def.pty\nkeyed Def.timeout_ms")], "no number may retire it";

    refuses_drop_that_leaves_no_message: [("string text = 1;", "oneof what { string text = 1 [(heph.feature) = \"def.note\"]; }")], [], "op heph.log: sends LogRequest itself, whose oneof can lose its arm to a `drop`";
    refuses_reshape_of_a_default_reply: [("bool done = 1;", "bool done = 1 [(heph.until) = 5];\n  Terminal state = 2 [(heph.since) = 5];")], [], "its `default` reply is as number 2 has it, but 5 retires PreflightReply.done";
    refuses_link_feature_on_what_a_plugin_sends: [("since: 3 side: HEPH", "since: 3 side: PLUGIN link: true")], [], "field Def.timeout_ms: needs `target.timeout`, a `link` feature of the plugin, and the plugin sends it";
    refuses_link_feature_on_a_value_a_plugin_sends: [
        ("since: 3 side: HEPH", "since: 3 side: PLUGIN link: true"),
        (TIMEOUT, ""),
        ("COLOUR_RED = 1;", "COLOUR_RED = 1;\n  COLOUR_BLUE = 2 [(heph.value_feature) = \"target.timeout\"];"),
    ], [], "field Shape.colour: needs `target.timeout`";

    // Ops.
    refuses_call_toward_plugin: [(PARSE, "{ id: 2 kind: CALL feature: \"driver\" }")], [], "is a `call` with a reply toward a plugin";
    refuses_op_toward_plugin_outside_a_component: [("side: PLUGIN scope: COMPONENT", "side: PLUGIN")], [], "neither a kind of component nor of scope `component`";
    refuses_component_op_without_feature: [(PARSE, "{ id: 2 kind: START }")], [], "it needs that kind's feature";
    refuses_op_of_the_other_sides_feature: [(LOG, "{ id: 4 kind: ONEWAY feature: \"driver\" }")], [], "is a feature of plugin";
    refuses_op_without_kind: [(LOG, "{ id: 4 }")], [], "has no `kind`";
    refuses_reused_op_id: [(PREFLIGHT, "{ id: 5 kind: START feature: \"driver.preflight\" }")], [], "has the id of";
    refuses_skipped_op_id: [("option (heph.unused_op) = 3;", "")], [], "op 3: is skipped";
    refuses_one_way_with_reply: [("returns (heph.None)", "returns (PreflightReply)")], [], "its reply has to be `heph.None`";
    refuses_one_way_with_reference: [("string text = 1;", "string text = 1;\n  uint32 run = 3 [(heph.ref) = \"run\"];")], [], "it carries no reference, but LogRequest.run is one";
    refuses_op_that_became_two: [(LOG_OP, "rpc Log(LogRequest) returns (heph.None) { option (heph.op) = { id: 4 kind: ONEWAY until: 5 }; }\n  rpc Print(LogRequest) returns (heph.None) { option (heph.op) = { id: 7 kind: ONEWAY since: 5 }; }\n  rpc Warn(LogRequest) returns (heph.None) { option (heph.op) = { id: 8 kind: ONEWAY since: 5 }; }")], [], "op heph.log: became heph.print and heph.warn with number 5, and nothing says which of them an older peer's call is for; keep the old op, and put the new one beside it with a feature of its own";
    refuses_ops_that_became_one: [(LOG_OP, "rpc Log(LogRequest) returns (heph.None) { option (heph.op) = { id: 4 kind: ONEWAY until: 5 }; }\n  rpc Warn(LogRequest) returns (heph.None) { option (heph.op) = { id: 7 kind: ONEWAY until: 5 }; }\n  rpc Print(LogRequest) returns (heph.None) { option (heph.op) = { id: 8 kind: ONEWAY since: 5 }; }")], [], "ops heph.log and heph.warn: are retired by number 5, which has heph.print in their place, and nothing says which of them it took over from; keep the old ops, and put the new one beside them with a feature of its own, or retire them by two numbers";
    refuses_op_replaced_by_another_kind: [(LOG_OP, "rpc Log(LogRequest) returns (heph.None) { option (heph.op) = { id: 4 kind: ONEWAY until: 5 }; }\n  rpc Print(LogRequest) returns (PreflightReply) { option (heph.op) = { id: 7 kind: START since: 5 }; }")], [], "op heph.print: is a `start`, and heph.log, which it takes over from, is a `oneway`: a peer that sent the one cannot take the answer of the other; keep the old op";
    refuses_removed_op_with_raw_payload: [(STDOUT, "{ id: 5 kind: START until: 5 }")], [], "op run.stdout: has a raw payload, and 5 retires run.stdout: no converter is applied to raw bytes";
    refuses_replaced_op_with_raw_payload: [(STDOUT, "{ id: 5 kind: START until: 5 }; }\n  rpc Print(PreflightRequest) returns (LogRequest) { option (heph.op) = { id: 7 kind: START since: 5 }")], [], "op run.stdout: has a raw payload, and 5 retires run.stdout";
    refuses_op_replaced_by_one_with_raw_payload: [(LOG_OP, "rpc Ask(PreflightRequest) returns (PreflightReply) { option (heph.op) = { id: 4 kind: START until: 5 }; }\n  rpc Fetch(PreflightRequest) returns (heph.Raw) { option (heph.op) = { id: 7 kind: START since: 5 }; }")], [], "op heph.fetch: has a raw payload, and 5 retires heph.ask";
    refuses_replaced_op_with_default_reply: [(PREFLIGHT, "{ id: 6 kind: START feature: \"driver.preflight\" until: 5 }; }\n  rpc Ready(PreflightRequest) returns (PreflightReply) { option (heph.op) = { id: 7 kind: START since: 5 }")], [], "op driver.ready: takes over from driver.preflight, whose feature `driver.preflight` has a `default` reply, and no converter is applied to a stated reply; keep the old op";
    refuses_reference_to_no_object:[("(heph.ref) = \"run\"", "(heph.ref) = \"runs\"")], [], "names the object `runs`";
    refuses_reference_that_is_no_position: [("uint32 run = 1", "string run = 1")], [], "it has to be a `uint32`";

    // Messages.
    refuses_bytes_in_a_view: [("string text = 1;", "bytes text = 1;")], [], "bytes are moved by a `raw` op";
    refuses_json: [("string hash = 1;", "string hash_json = 1;")], [("keyed Def.hash", "keyed Def.hash_json")], "carries JSON";
    refuses_unset_without_oneof: [("message Terminal {", "message Terminal {\n  option (heph.unset) = true;")], [], "is marked `unset`, but has no oneof";
    refuses_implicit_presence: [("uint32 rows = 1;", "uint32 rows = 1 [features.field_presence = IMPLICIT];")], [], "has no explicit presence";
    refuses_closed_enum: [("COLOUR_UNSPECIFIED = 0;", "option features.enum_type = CLOSED;\n  COLOUR_UNSPECIFIED = 0;")], [], "is closed";
    refuses_message_nothing_carries: [("Terminal terminal = 6", "uint32 terminal = 6")], [("not_keyed Terminal.rows\n", "")], "is carried by no op";
    refuses_a_secret_reference: [("(heph.ref) = \"run\"", "(heph.ref) = \"run\", (heph.secret) = true")], [], "field ParseRequest.run: is a reference marked `secret`";
    refuses_records_of_no_file:[("  option (heph.file) = true;\n", "")], [], "no message marked `file`";

    // The cancel message.
    refuses_no_cancel_message: [("message Stop {\n  option (heph.cancel) = true;", "message Stop {"), ("Colour colour = 1;\n    string name = 2;", "Colour colour = 1;\n    Stop name = 2;")], [], "one message is marked `cancel`, not []";
    refuses_two_cancel_messages: [("message Terminal {", "message Terminal {\n  option (heph.cancel) = true;")], [], "one message is marked `cancel`, not [Stop, Terminal]";
    refuses_reference_in_a_cancel: [("Why why = 1;", "Why why = 1;\n  uint32 run = 2 [(heph.ref) = \"run\"];")], [], "field Stop.run: is a reference in the cancel message";
    refuses_a_cancel_that_can_be_refused: [("WHY_ASKED = 1;", "WHY_ASKED = 1;\n  WHY_LATE = 2 [(heph.value_feature) = \"target.timeout\"];")], [], "field Stop.why: holds what `target.timeout` adds, which has to be `drop`";

    // Marks.
    refuses_field_without_mark: [], [("not_keyed Def.labels\n", "")], "is neither `keyed` nor `not_keyed`";
    refuses_field_with_both_marks: [], [("not_keyed Def.labels", "not_keyed Def.hash\nnot_keyed Def.labels")], "both `keyed` and `not_keyed`";
    refuses_mark_on_no_field: [], [("not_keyed Def.labels", "not_keyed Def.label\nnot_keyed Def.labels")], "there is no such field";
    refuses_mark_on_no_message: [], [("no_key Shape", "no_key Shade x\nno_key Shape")], "there is no such message";
    refuses_message_in_no_list: [], [("no_key ParseReply an envelope\n", "")], "is neither part of a target's identity";
    refuses_run_sees_without_reason: [], [(" the driver's def hash holds it", "")], "needs its reason";
    refuses_run_unseen_without_reason: [], [(" a note is only shown", "")], "needs its reason";
    refuses_run_sees_and_run_unseen: [], [("run_sees Def.pty", "run_sees Def.note a reason\nrun_sees Def.pty")], "is marked both `run_sees` and `run_unseen`";
    refuses_run_sees_on_a_keyed_field: [], [("run_sees Def.pty", "run_sees Def.hash a reason\nrun_sees Def.pty")], "field Def.hash: is `keyed`, and says what a run sees";
    refuses_run_sees_in_display_only: [], [("run_unseen Def.note", "run_sees LogRequest.text a reason\nrun_unseen Def.note")], "field LogRequest.text: says what a run sees, in a message that is `display_only`";
    refuses_keyed_in_display_only: [], [("keyed Def.timeout_ms", "keyed Def.timeout_ms\nkeyed LogRequest.text")], "in a message that is `display_only`";
    refuses_keyed_of_display_only: [("Terminal terminal = 6", "LogRequest terminal = 6"), ("message Terminal {\n  uint32 rows = 1;\n}\n", "")], [("not_keyed Def.terminal\nnot_keyed Terminal.rows\n", ""), ("keyed Def.timeout_ms", "keyed Def.terminal\nkeyed Def.timeout_ms")], "but LogRequest is `display_only`";
    refuses_keyed_that_reaches_unset: [("uint32 rows = 1;", "Shape rows = 1;")], [("not_keyed Def.terminal\n", ""), ("not_keyed Terminal.rows\n", "not_keyed Shape.colour\nnot_keyed Shape.name\n"), ("no_key Shape what a plugin declares\n", ""), ("keyed Def.timeout_ms", "keyed Def.terminal\nkeyed Def.timeout_ms\nkeyed Terminal.rows")], "reaches Shape, which is `unset`";
}

/// A key that holds `Def.terminal` holds nothing of `rows` here, so a dropped arm of it changes no
/// key. An `Error` is in the message of a failed run in the same way.
#[test]
fn keyed_may_hold_an_unset_message_that_no_key_covers() {
    let schema = with(TOY, &[("uint32 rows = 1;", "Shape rows = 1;")]);
    let marks = with(
        MARKS,
        &[
            ("not_keyed Def.terminal\n", ""),
            (
                "not_keyed Terminal.rows\n",
                "not_keyed Shape.colour\nnot_keyed Shape.name\nnot_keyed Terminal.rows\n",
            ),
            ("no_key Shape what a plugin declares\n", ""),
            (
                "keyed Def.timeout_ms",
                "keyed Def.terminal\nkeyed Def.timeout_ms",
            ),
        ],
    );
    load(&schema, &marks).expect("what is not keyed adds nothing to a key");
}
