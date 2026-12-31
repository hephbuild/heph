//! What a session refuses in an incoming message, and what it takes, at every protocol number. The
//! other side is not a session here: it writes bytes that no session would send.

use super::error_message::{Cancelled, Failed};
use super::features::{self, NEWEST};
use super::numbers::told;
use super::ops::driver::op::{Events, Parse};
use super::ops::executor::op::{NoteDep, Result as Results};
use super::ops::heph::op::Log;
use super::ops::plugin::op::Create;
use super::session::{Limits, Line, Session};
use super::setup::{Nothing, SCHEMA, block_on, connect, features_at, line_at};
use super::{pb, wire};
use anyhow::anyhow;
use buffa::{Message as _, UnknownField, UnknownFieldData, UnknownFields};
use pb::shape::Kind;
use plugin_abi::feature::{Absent, Feature, Features, Why};
use plugin_abi::link::{self, Failure, Message, Object, Refusal};
use plugin_abi::op::{Arrived as _, Op, Remote as _, RequestOut, Starts as _};
use std::ops::Range;
use std::sync::Arc;

/// Brings bytes to a session. Returns the error of the session, or `None` if it takes them.
type Way = fn(&Line, &[u8]) -> Option<String>;

const SERVED: &str = "it was served";

/// Brings the bytes as the request of an op that this side serves and the other side starts.
fn request<O: Op<Session>>(line: &Line, data: &[u8]) -> Option<String> {
    let root = line.serve(|arrived| {
        arrived.start::<O>(|_, _, reply| reply.with(async { Err(anyhow!(SERVED)) }))
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let answer = connection.peer().start(O::ID, data, link::Refs::none());
    refusal::<O>(told(block_on(answer)))
}

/// The same for an op that the other side calls.
fn called<O: Op<Session>>(line: &Line, data: &[u8]) -> Option<String> {
    let root = line.serve(|arrived| arrived.call::<O>(|_, _| Err(anyhow!(SERVED))));
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let answer = connection.peer().call(O::ID, data, link::Refs::none());
    refusal::<O>(told(answer))
}

fn refusal<O: Op<Session>>(answer: Result<Message, String>) -> Option<String> {
    let error = answer.map(drop).expect_err("the handler fails");
    let start = format!("the request of {}: ", O::NAME);
    assert!(error == SERVED || error.starts_with(&start), "{error}");
    (error != SERVED).then_some(error)
}

/// The same for a one-way op. It is sent as a call, because the sender of a one-way message is not
/// told of a refusal. The session counts the refusal in both cases.
fn one_way<O: Op<Session>>(line: &Line, data: &[u8]) -> Option<String> {
    let root = line.serve(|arrived| arrived.notify::<O>(|_, _| ()));
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let before = line.unserved();
    let answer = told(connection.peer().call(O::ID, data, link::Refs::none()));
    assert_eq!(line.unserved() - before, u64::from(answer.is_err()));
    answer.err()
}

/// Answers everything with the same bytes.
struct Answers(Vec<u8>, fn(Vec<u8>) -> link::Outcome);

impl Object for Answers {
    fn call(&self, _: u32, _: link::Request<'_>, _: link::Peer) -> link::Outcome {
        (self.1)(self.0.clone())
    }

    fn start(self: Arc<Self>, _: u32, _: link::Request<'_>, _: &link::Start) -> link::Started {
        link::Started::Ready((self.1)(self.0.clone()))
    }
}

/// Brings the bytes as the reply to an op that this side starts.
fn reply<O: Op<Session>>(line: &Line, data: &[u8]) -> Option<String>
where
    RequestOut<'static, O, Session>: Default,
{
    let answers = Answers(data.to_vec(), |data| {
        Ok(Message::new(data, link::Refs::none()))
    });
    let connection = connect(Arc::new(answers), Arc::new(Nothing));
    let remote = line.root(connection.peer());
    let answer = block_on(remote.start::<O>(Default::default()));
    let error = format!("{:#}", answer.err()?);
    let start = format!("the reply of {}: ", O::NAME);
    assert!(error.starts_with(&start), "{error}");
    Some(error)
}

/// `why` is `None` when the session has to take the bytes.
#[track_caller]
fn says(way: Way, line: &Line, data: &[u8], why: Option<&str>, number: u32) {
    let got = way(line, data);
    let as_expected = match (&got, why) {
        (Some(error), Some(why)) => error.ends_with(&format!(": {why}")),
        (got, why) => got.is_none() && why.is_none(),
    };
    assert!(as_expected, "at {number}: {got:?}, and not {why:?}");
}

fn unknown() -> UnknownFields {
    let mut fields = UnknownFields::new();
    fields.push(UnknownField {
        number: 99,
        data: UnknownFieldData::Varint(1),
    });
    fields
}

fn event(kind: Option<wire::event::Kind>) -> wire::EventsRequest {
    let event = wire::Event {
        kind,
        ..Default::default()
    };
    wire::EventsRequest {
        events: vec![event],
        ..Default::default()
    }
}

fn driver(shape: wire::Shape) -> wire::CreateReply {
    let decl = wire::DriverDecl {
        options: [("o".to_owned(), shape)].into(),
        ..Default::default()
    };
    component(Some(decl.into()))
}

fn component(kind: Option<wire::component::Kind>) -> wire::CreateReply {
    let component = wire::Component {
        kind,
        ..Default::default()
    };
    wire::CreateReply {
        components: vec![component],
        ..Default::default()
    }
}

fn shape(kind: wire::shape::Kind) -> wire::Shape {
    wire::Shape {
        kind: Some(kind),
        ..Default::default()
    }
}

fn parsed(def: wire::Def) -> wire::ParseReply {
    wire::ParseReply {
        def: def.into(),
        ..Default::default()
    }
}

fn with_terminal(terminal: wire::Terminal) -> wire::ParseReply {
    parsed(wire::Def {
        terminal: terminal.into(),
        ..Default::default()
    })
}

fn result(artifact: wire::Artifact) -> wire::ResultReply {
    wire::ResultReply {
        artifacts: vec![artifact],
        ..Default::default()
    }
}

fn log(part: wire::LogPart) -> wire::LogRequest {
    wire::LogRequest {
        parts: vec![part],
        ..Default::default()
    }
}

/// The line of a connection where the feature `off` is on at the other side, but off on this side.
fn lacking(number: u32, off: &Feature) -> Line {
    let receiving = Features::new(features::ALL, |f| {
        (f == off || f.since > number).then_some(Why::Predates)
    });
    let sending = features_at(number);
    Line::new(&SCHEMA, number, sending, receiving, &Limits::default())
}

/// The error names the feature. For a message that no converter reads, it does so below the number
/// of the feature, too. For the other messages, the number is checked first there, and
/// `not_live_is_refused` covers that.
#[test]
fn off_element_is_refused() {
    let target = wire::log_part::Part::from(wire::Addr::default());
    let target = wire::LogPart {
        part: Some(target),
        ..Default::default()
    };
    let note = wire::Def {
        note: Some("a note".into()),
        ..Default::default()
    };
    let file = wire::Artifact {
        file: wire::LocalFile::default().into(),
        ..Default::default()
    };
    let blue = wire::LogRequest {
        colour: Some(wire::COLOUR_BLUE),
        ..Default::default()
    };
    let finished = event(Some(wire::Finished::default().into()));
    let size = driver(shape(wire::shape::Kind::Size(1)));
    let blue_shape = driver(shape(wire::shape::Kind::Colour(wire::COLOUR_BLUE)));
    let runner = component(Some(wire::RunnerDecl::default().into()));
    #[rustfmt::skip]
    let rows: [(u32, &Feature, Way, Vec<u8>, &str); 9] = [
        (1, &features::EVENT_FINISHED, request::<Events>, finished.encode_to_vec(), "Event.finished"),
        (1, &features::LOG_TARGET, one_way::<Log>, log(target).encode_to_vec(), "LogPart.target"),
        (1, &features::COLOUR_BLUE, one_way::<Log>, blue.encode_to_vec(), "LogRequest.colour"),
        (1, &features::SHAPE_SIZE, reply::<Create>, size.encode_to_vec(), "Shape.size"),
        (1, &features::COLOUR_BLUE, reply::<Create>, blue_shape.encode_to_vec(), "Shape.colour"),
        (1, &features::RUNNER, reply::<Create>, runner.encode_to_vec(), "Component.runner"),
        (4, &features::DEF_NOTE, reply::<Parse>, parsed(note).encode_to_vec(), "Def.note"),
        (5, &features::RUN_ATTACHED, reply::<Parse>, with_terminal(wire::Terminal::default()).encode_to_vec(), "Def.terminal"),
        (12, &features::ARTIFACT_LOCAL_PATH, reply::<Results>, result(file).encode_to_vec(), "Artifact.file"),
    ];
    for (from, feature, way, data, at) in rows {
        let name = feature.name;
        let why = format!("{at} is set, but `{name}` is off on this plugin connection");
        for number in from..=NEWEST {
            says(way, &lacking(number, feature), &data, Some(&why), number);
            let has = feature.since <= number;
            let why = (!has).then_some(&*why);
            says(way, &line_at(number), &data, why, number);
        }
    }
}

#[test]
fn unknown_field_is_refused() {
    let __buffa_unknown_fields = unknown();
    let addr = wire::Addr {
        __buffa_unknown_fields: unknown(),
        ..Default::default()
    };
    let started = wire::Event {
        kind: Some(wire::event::Kind::Started("//a:b".into())),
        __buffa_unknown_fields: unknown(),
    };
    let events = wire::EventsRequest {
        events: vec![started],
        ..Default::default()
    };
    let parse = wire::ParseRequest {
        addr: addr.clone().into(),
        ..Default::default()
    };
    let note_dep = wire::NoteDepRequest {
        addr: addr.clone().into(),
        ..Default::default()
    };
    let wanted = wire::ResultRequest {
        addr: addr.into(),
        ..Default::default()
    };
    let line = wire::LogRequest {
        __buffa_unknown_fields: unknown(),
        ..Default::default()
    };
    let shape = driver(wire::Shape {
        __buffa_unknown_fields: unknown(),
        ..Default::default()
    });
    let def = parsed(wire::Def {
        __buffa_unknown_fields: unknown(),
        ..Default::default()
    });
    let artifact = result(wire::Artifact {
        __buffa_unknown_fields,
        ..Default::default()
    });
    // Each kind of payload: a message or a view, in a request or a reply, with a converter or
    // without.
    #[rustfmt::skip]
    let rows: [(Way, Vec<u8>, &str); 8] = [
        (request::<Events>, events.encode_to_vec(), "Event"),
        (request::<Parse>, parse.encode_to_vec(), "Addr"),
        (called::<NoteDep>, note_dep.encode_to_vec(), "Addr"),
        (request::<Results>, wanted.encode_to_vec(), "Addr"),
        (one_way::<Log>, line.encode_to_vec(), "LogRequest"),
        (reply::<Create>, shape.encode_to_vec(), "Shape"),
        (reply::<Parse>, def.encode_to_vec(), "Def"),
        (reply::<Results>, artifact.encode_to_vec(), "Artifact"),
    ];
    for (way, data, at) in rows {
        let why = format!("{at} has a field 99, which is unknown");
        for number in 1..=NEWEST {
            says(way, &line_at(number), &data, Some(&why), number);
        }
    }
}

#[test]
fn unknown_enum_value_is_refused() {
    let finished = wire::Finished {
        colours: [("a".to_owned(), 77)].into(),
        ..Default::default()
    };
    let palette = wire::LogRequest {
        palette: vec![wire::COLOUR_RED, 77],
        ..Default::default()
    };
    let kind = wire::Terminal {
        kind: Some(77),
        ..Default::default()
    };
    let colour = driver(shape(wire::shape::Kind::Colour(77)));
    #[rustfmt::skip]
    let rows: [(Range<u32>, Way, Vec<u8>, &str); 4] = [
        (9..NEWEST + 1, request::<Events>, event(Some(finished.into())).encode_to_vec(), "Finished.colours"),
        (1..NEWEST + 1, one_way::<Log>, palette.encode_to_vec(), "LogRequest.palette"),
        (1..NEWEST + 1, reply::<Create>, colour.encode_to_vec(), "Shape.colour"),
        // Refused before its converter runs, which would give an answer of its own.
        (5..12, reply::<Parse>, with_terminal(kind).encode_to_vec(), "Terminal.kind"),
    ];
    for (numbers, way, data, at) in rows {
        let why = format!("{at} has the value 77, which is unknown");
        for number in numbers {
            says(way, &line_at(number), &data, Some(&why), number);
        }
    }
}

#[test]
fn missing_arm_is_refused() {
    #[rustfmt::skip]
    let rows: [(Way, Vec<u8>, &str); 3] = [
        (request::<Events>, event(None).encode_to_vec(), "Event.kind"),
        (one_way::<Log>, log(wire::LogPart::default()).encode_to_vec(), "LogPart.part"),
        (reply::<Create>, component(None).encode_to_vec(), "Component.kind"),
    ];
    for (way, data, at) in rows {
        let why = format!("{at} is not set to anything");
        for number in 1..=NEWEST {
            says(way, &line_at(number), &data, Some(&why), number);
        }
    }
}

/// An element that a protocol number added or removed, with the numbers that have it. The last text
/// is the error from number 12 on, where a removed element is an unknown field.
type Changed = (Way, Vec<u8>, &'static str, Range<u32>, &'static str);

fn changed() -> [Changed; 7] {
    let pty = wire::Def {
        pty: Some(true),
        ..Default::default()
    };
    let note = wire::Def {
        note: Some("a note".into()),
        ..Default::default()
    };
    let path = wire::Artifact {
        path: Some("/a".into()),
        ..Default::default()
    };
    let file = wire::Artifact {
        file: wire::LocalFile {
            path: Some("/a".into()),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    let output = wire::ResultRequest {
        output: Some("out".into()),
        ..Default::default()
    };
    let outputs = wire::ResultRequest {
        outputs: vec!["out".into()],
        ..Default::default()
    };
    let terminal = with_terminal(wire::Terminal::default());
    let end = NEWEST + 1;
    #[rustfmt::skip]
    let rows: [Changed; 7] = [
        (reply::<Parse>, parsed(pty).encode_to_vec(), "Def.pty", 1..5, "Def has a field 3"),
        (reply::<Parse>, parsed(note).encode_to_vec(), "Def.note", 4..end, ""),
        (reply::<Parse>, terminal.encode_to_vec(), "Def.terminal", 5..end, ""),
        (reply::<Results>, result(path).encode_to_vec(), "Artifact.path", 1..12, "Artifact has a field 3"),
        (reply::<Results>, result(file).encode_to_vec(), "Artifact.file", 12..end, ""),
        (request::<Results>, output.encode_to_vec(), "ResultRequest.output", 1..12, "ResultRequest has a field 2"),
        (request::<Results>, outputs.encode_to_vec(), "ResultRequest.outputs", 12..end, ""),
    ];
    rows
}

/// Covers the numbers below 12, whose messages go through a converter.
#[test]
fn not_live_is_refused() {
    for (way, data, at, live, _) in changed() {
        for number in 1..12 {
            let why = format!("{at} is set, but protocol {number} does not have it");
            let why = (!live.contains(&number)).then_some(&*why);
            says(way, &line_at(number), &data, why, number);
        }
    }
}

/// From number 12 on, no converter reads these messages. The session must check them all the same.
#[test]
fn newest_is_still_checked() {
    let mut refused = 0;
    for (way, data, _, live, gone) in changed() {
        for number in 12..=NEWEST {
            let why = format!("{gone}, which is unknown");
            let why = (!live.contains(&number)).then_some(&*why);
            refused += u32::from(why.is_some());
            says(way, &line_at(number), &data, why, number);
        }
    }
    assert_eq!(refused, 3 * (NEWEST - 11));
}

/// Such a reply fails however it is read, and at every number. Otherwise an op whose empty reply is
/// valid would succeed with nothing.
#[test]
fn a_reply_that_is_no_message_is_a_failure() {
    let ways: [(&str, Way); 2] = [("owned", reply::<Parse>), ("a view", reply::<Results>)];
    for (read, way) in ways {
        for number in 1..=NEWEST {
            let error = way(&line_at(number), &[0xff; 12]);
            assert!(error.is_some(), "{read}, at {number}");
        }
    }
}

fn texts(error: &anyhow::Error) -> Vec<String> {
    error.chain().map(ToString::to_string).collect()
}

/// This side reads what it can of an error, and leaves out what it does not know.
#[test]
fn error_is_never_refused() {
    let error = |typed| wire::Error {
        frames: vec!["a".into()],
        causes: vec!["c".into()],
        typed,
        ..Default::default()
    };
    // An arm that a newer protocol adds is an unknown field here, like any other.
    let added = wire::Error {
        __buffa_unknown_fields: unknown(),
        ..error(None)
    };
    let newer = wire::error::Absent {
        feature: Some("target.next".into()),
        lacks: Some(77),
        ..Default::default()
    };
    let addr = wire::Addr {
        package: Some("x".into()),
        name: Some("y".into()),
        ..Default::default()
    };
    let not_known = "`target.next` is not known here";
    let unreadable = "the call failed, and its error is unreadable";
    #[rustfmt::skip]
    let rows: [(Vec<u8>, Range<u32>, &[&str]); 5] = [
        (added.encode_to_vec(), 1..NEWEST + 1, &["a", "c"]),
        (error(Some(newer.into())).encode_to_vec(), 1..NEWEST + 1, &["a", not_known, "c"]),
        // This arm belongs to a feature that number 11 added.
        (error(Some(addr.clone().into())).encode_to_vec(), 1..11, &["a", "c"]),
        (error(Some(addr.into())).encode_to_vec(), 11..NEWEST + 1, &["a", "//x:y failed", "c"]),
        (vec![0xff; 12], 1..NEWEST + 1, &[unreadable]),
    ];
    for (data, numbers, says) in rows {
        for number in numbers {
            let answers = Answers(data.clone(), |data| Err(Refusal::Error(data.into())));
            let connection = connect(Arc::new(answers), Arc::new(Nothing));
            let remote = line_at(number).root(connection.peer());
            let started = block_on(remote.start::<Events>(pb::EventsRequest::default()));
            let called = remote.call::<NoteDep>(pb::NoteDepRequestView::default());
            let errors = [started.map(drop), called.map(drop)];
            for error in errors.map(|failed| failed.expect_err("an error")) {
                let mut texts = texts(&error);
                // The rest of the chain says what is wrong with the bytes.
                texts.truncate(says.len());
                assert_eq!(texts, says, "at {number}");
            }
        }
    }
}

/// An error without `typed` is an ordinary error, and its frames are the whole chain. A message may
/// hold one.
#[test]
fn error_without_typed() {
    for number in 1..=NEWEST {
        let line = line_at(number);
        let root = line.serve(|arrived| {
            arrived.start::<Events>(|_, _, reply| {
                reply.with(async { Err(anyhow!("c").context("b").context("a")) })
            })
        });
        let connection = connect(root.into_object(), Arc::new(Nothing));
        let failed = connection.peer().start(Events::ID, &[], link::Refs::none());
        let Err(Failure::Error(message)) = block_on(failed) else {
            panic!("it fails, at {number}");
        };
        let sent = wire::Error::decode_from_slice(&message.data).expect("an error");
        let ordinary = wire::Error {
            frames: ["a", "b", "c"].map(Into::into).into(),
            ..Default::default()
        };
        assert_eq!(sent, ordinary);

        let remote = line.root(connection.peer());
        let failed = block_on(remote.start::<Events>(pb::EventsRequest::default()));
        let error = failed.expect_err("it fails");
        assert_eq!(texts(&error), ["a", "b", "c"]);
        assert!(error.downcast_ref::<Absent>().is_none());
        assert!(error.downcast_ref::<Cancelled>().is_none());
        assert!(error.downcast_ref::<Failed>().is_none());

        let held = wire::EventsReply {
            failed: ordinary.into(),
            ..Default::default()
        };
        says(reply::<Events>, &line, &held.encode_to_vec(), None, number);
    }
}

fn pb_shape(kind: impl Into<Kind>) -> pb::Shape {
    pb::Shape {
        kind: Some(kind.into()),
        ..Default::default()
    }
}

/// What a peer at `number` gets of a shape. The shape is sent as a field and in a map. Both must
/// arrive, and be the same.
#[track_caller]
fn arrives(number: u32, shape: pb::Shape) -> pb::Shape {
    let line = line_at(number);
    let decl = pb::DriverDecl {
        shape: shape.clone().into(),
        options: [("o".to_owned(), shape)].into(),
        ..Default::default()
    };
    let component = pb::Component {
        kind: Some(decl.into()),
        ..Default::default()
    };
    let created = pb::CreateReply {
        components: vec![component],
        ..Default::default()
    };
    let root = line.serve(move |arrived| {
        let created = created.clone();
        arrived.start::<Create>(|_, _, reply| {
            reply.with(async move { Ok((created, Default::default())) })
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let remote = line.root(connection.peer());
    let created = block_on(remote.start::<Create>(pb::CreateRequest::default()));
    let (mut created, _) = created.expect("it is taken");
    let component = created.components.pop().expect("the driver");
    let mut decl = match component.kind {
        Some(pb::component::Kind::Driver(decl)) => decl,
        _ => Default::default(),
    };
    let shape = decl.shape.into_option().expect("the field is set");
    assert_eq!(decl.options.remove("o").as_ref(), Some(&shape));
    shape
}

/// The toy's `Shape` stands for the `ParamType` of heph's protocol. One without an arm means any
/// type.
#[test]
fn unknown_param_type_is_any() {
    let any = pb::Shape::default;
    assert_eq!(arrives(7, pb_shape(Kind::Size(3))), any());
    assert_eq!(arrives(8, pb_shape(Kind::Size(3))), pb_shape(Kind::Size(3)));
    // A plugin may send "any type" itself.
    assert_eq!(arrives(NEWEST, any()), any());
}

/// An entry of a union that the peer does not know becomes "any type". If it were left out, the
/// union could end up empty, and no value would fit it.
#[test]
fn union_entries_stay() {
    let union = |shapes| {
        pb_shape(pb::shape::Union {
            shapes,
            ..Default::default()
        })
    };
    let blue = || pb_shape(Kind::Colour(pb::Colour::Blue.into()));
    let name = || pb_shape(Kind::Name("x".into()));
    let any = pb::Shape::default;
    let newer = union(vec![pb_shape(Kind::Size(3)), blue()]);
    assert_eq!(arrives(6, newer), union(vec![any(), any()]));
    let mixed = union(vec![pb_shape(Kind::Size(3)), name(), blue()]);
    assert_eq!(arrives(7, mixed), union(vec![any(), name(), blue()]));
}

/// When the peer does not know the value of an arm, the whole arm is left out.
#[test]
fn new_scalar_is_any() {
    let colour = |colour: pb::Colour| pb_shape(Kind::Colour(colour.into()));
    let blue = || colour(pb::Colour::Blue);
    assert_eq!(arrives(6, blue()), pb::Shape::default());
    assert_eq!(arrives(7, blue()), blue());
    let red = || colour(pb::Colour::Red);
    assert_eq!(arrives(6, red()), red());
}
