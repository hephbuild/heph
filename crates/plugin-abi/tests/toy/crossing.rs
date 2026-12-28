//! What a sender lets out, what a receiver takes, and the way between the two trees.

use super::{features, pb, wire};
use buffa::{Message as _, MessageView as _, UnknownField, UnknownFieldData, ViewEncode as _};
use pb::viewed::__buffa::view::oneof::log_part::Part;
use plugin_abi::agree::Switch;
use plugin_abi::codec::{Bad, Message, Newest, Past, Refused, What};
use plugin_abi::feature::{Absent, Fallback, Fault, Feature, Features, Side, Why};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// Counts what each thread allocates.
struct Counting;

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every call goes to `System` as it came; the counter is a `const` thread local without a
// destructor, so it never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.set(ALLOCATED.get() + 1);
        // SAFETY: the caller's promise about `layout` is `System`'s, too.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: `at` came from `alloc` above, so from `System`, with this layout.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

pub fn allocations<R>(f: impl FnOnce() -> R) -> (usize, R) {
    let before = ALLOCATED.get();
    let result = f();
    (ALLOCATED.get() - before, result)
}

pub fn without(off: &[&Feature]) -> Features {
    Features::new(features::ALL, |f| off.contains(&f).then_some(Why::Predates))
}

fn unknown() -> buffa::UnknownFields {
    let mut fields = buffa::UnknownFields::new();
    fields.push(UnknownField {
        number: 99,
        data: UnknownFieldData::Varint(1),
    });
    fields
}

fn shapes() -> pb::Shape {
    use pb::shape::{Kind, Union};
    let shape = |kind| pb::Shape {
        kind: Some(kind),
        ..Default::default()
    };
    shape(Kind::from(Union {
        shapes: vec![
            shape(Kind::Name("x".into())),
            shape(Kind::Size(3)),
            shape(Kind::Colour(pb::Colour::Blue.into())),
            shape(Kind::Colour(pb::Colour::Red.into())),
            pb::Shape::default(),
        ],
        ..Default::default()
    }))
}

fn finished() -> pb::Event {
    let finished = pb::Finished {
        addr: Some("//a:b".into()),
        colours: [("a", pb::Colour::Red), ("b", pb::Colour::Blue)]
            .map(|(k, v)| (k.to_owned(), v.into()))
            .into(),
        ..Default::default()
    };
    pb::Event {
        kind: Some(finished.into()),
        ..Default::default()
    }
}

/// With a value that may be unknown.
fn coloured(value: i32) -> pb::Finished {
    pb::Finished {
        colours: [("a".to_owned(), value.into())].into(),
        ..Default::default()
    }
}

fn started() -> pb::Event {
    pb::Event {
        kind: Some(pb::event::Kind::Started("//a:b".into())),
        ..Default::default()
    }
}

pub fn events() -> pb::EventsRequest {
    pb::EventsRequest {
        events: vec![finished(), started(), finished()],
        ..Default::default()
    }
}

pub fn components() -> pb::CreateReply {
    let component = |name: &str, kind: pb::component::Kind| pb::Component {
        name: Some(name.into()),
        object: Some(0),
        kind: Some(kind),
        ..Default::default()
    };
    let driver = pb::DriverDecl {
        shape: Some(shapes()).into(),
        options: [("o".to_owned(), shapes())].into(),
        ..Default::default()
    };
    pb::CreateReply {
        agreed: Some(vec![1, 2]),
        components: vec![
            component("d", driver.into()),
            component("r", pb::RunnerDecl::default().into()),
        ],
        ..Default::default()
    }
}

fn def() -> pb::Def {
    pb::Def {
        hash: Some("h".into()),
        labels: [("k".to_owned(), "v".to_owned())].into(),
        timeout_ms: Some(5),
        note: Some("n".into()),
        terminal: pb::Terminal::default().with_pty(true).into(),
        ..Default::default()
    }
}

pub fn addr() -> pb::Addr {
    pb::Addr {
        package: Some("p".into()),
        args: [("a".to_owned(), "1".to_owned())].into(),
        ..Default::default()
    }
}

fn target() -> pb::LogPart {
    pb::LogPart {
        part: Some(addr().into()),
        ..Default::default()
    }
}

pub fn log() -> pb::LogRequest {
    pb::LogRequest {
        text: Some("t".into()),
        colour: Some(pb::Colour::Blue.into()),
        parts: vec![
            target(),
            pb::LogPart {
                part: Some(pb::viewed::__buffa::oneof::log_part::Part::Text("t".into())),
                ..Default::default()
            },
        ],
        palette: vec![pb::Colour::Blue.into(), pb::Colour::Red.into()],
        named: [("a".to_owned(), target())].into(),
        ..Default::default()
    }
}

fn result() -> pb::ResultReply {
    pb::ResultReply {
        artifacts: vec![pb::Artifact {
            name: Some("a".into()),
            content: Some(0),
            file: pb::LocalFile::default().with_path("/a").into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// Runs a block with each of the messages above, in which everything is set. Its type is `Pb`.
macro_rules! each_message {
    (|$message:ident| $do:block) => {
        each_message!(@ $message $do events EventsRequest);
        each_message!(@ $message $do components CreateReply);
        each_message!(@ $message $do def Def);
        each_message!(@ $message $do log LogRequest);
        each_message!(@ $message $do result ResultReply);
    };
    (@ $message:ident $do:block $make:ident $T:ident) => {{
        type Pb = pb::$T;
        let mut $message = $make();
        $do
    }};
}

#[test]
fn a_sender_leaves_out_what_is_dropped() {
    let off = without(&[
        &features::DEF_NOTE,
        &features::ARTIFACT_LOCAL_PATH,
        &features::COLOUR_BLUE,
        &features::LOG_TARGET,
    ]);
    let mut def = def();
    def.outgoing(&off).expect("goes out");
    assert_eq!((def.note, def.timeout_ms), (None, Some(5)));

    // Through views, too.
    let bytes = result().encode_to_vec();
    let mut view = pb::ResultReplyView::decode_view(&bytes).expect("a view");
    view.outgoing(&off).expect("goes out");
    let sent = pb::ResultReply::decode_from_slice(&view.encode_to_vec()).expect("decodes");
    let artifact = sent.artifacts.first().expect("the artifact");
    assert_eq!((artifact.file.is_set(), artifact.content), (false, Some(0)));

    // A feature inside a message that a number brought, of that same number: the message stays.
    let mut reply = result();
    let of = |reply: &pb::ResultReply| reply.artifacts.first().map(|a| (*a.file).clone());
    let file = pb::LocalFile::default().with_path("/a");
    reply.artifacts[0].file = file.clone().with_modified("noon").into();
    let on = without(&[]);
    reply.outgoing(&on).expect("goes out");
    assert_eq!(of(&reply), Some(file.clone().with_modified("noon")));
    let unmodified = without(&[&features::ARTIFACT_MODIFIED]);
    reply.outgoing(&unmodified).expect("goes out");
    assert_eq!(of(&reply), Some(file));

    let bytes = log().encode_to_vec();
    let mut view = pb::LogRequestView::decode_view(&bytes).expect("a view");
    let mut owned = log();
    view.outgoing(&off).expect("goes out");
    owned.outgoing(&off).expect("goes out");
    assert_eq!(view.encode_to_vec(), owned.encode_to_vec());
    assert_eq!(owned.colour, None);
    assert_eq!(owned.palette, [pb::Colour::Red]);
    assert_eq!((owned.parts.len(), owned.named.len()), (1, 0));
}

#[test]
fn an_entry_left_without_an_arm_is_left_out() {
    let mut events = events();
    events
        .outgoing(&without(&[&features::EVENT_FINISHED]))
        .expect("goes out");
    assert_eq!(events.events, [started()]);

    let mut reply = components();
    reply
        .outgoing(&without(&[&features::RUNNER]))
        .expect("goes out");
    let names: Vec<_> = reply.components.iter().map(|c| c.name.as_deref()).collect();
    assert_eq!(names, [Some("d")]);
}

/// No arm is any shape there, so a union of what the peer does not know is not an empty one.
#[test]
fn an_unset_message_stays_without_its_arm() {
    let off = without(&[&features::SHAPE_SIZE, &features::COLOUR_BLUE]);
    let mut shape = shapes();
    shape.outgoing(&off).expect("goes out");
    let Some(pb::shape::Kind::OneOf(union)) = shape.kind else {
        panic!("the union is gone");
    };
    let set: Vec<bool> = union.shapes.iter().map(|s| s.kind.is_some()).collect();
    assert_eq!(set, [true, false, false, true, false]);
}

#[test]
fn a_sender_refuses_what_may_not_be_dropped() {
    let refused = def()
        .outgoing(&without(&[&features::TARGET_TIMEOUT]))
        .expect_err("a timeout nobody keeps");
    let error = anyhow::Error::from(refused);
    let absent = error.downcast_ref::<Absent>().expect("typed");
    assert_eq!(absent.feature, &features::TARGET_TIMEOUT);
    assert_eq!(
        format!("{error:#}"),
        "Def.timeout_ms cannot be sent: this heph is older than `target.timeout`: a target cannot \
         set a timeout; upgrade heph"
    );
}

/// Whichever features are off: what a sender lets out, a receiver with the same features takes,
/// and a refusal is only ever for a feature that is off and says `refuse`.
#[test]
fn a_sender_never_lets_out_what_is_off() {
    let mut refusals = 0;
    for bits in 0..1u32 << features::ALL.len() {
        let off: Vec<&Feature> = features::ALL
            .iter()
            .copied()
            .filter(|f| bits & (1 << f.index) != 0)
            .collect();
        let on = without(&off);
        each_message!(|message| {
            match message.outgoing(&on) {
                Ok(()) => {
                    let bytes = message.encode_to_vec();
                    let got = Pb::decode_from_slice(&bytes).expect("decodes");
                    got.incoming(&on).expect("the receiver takes it");
                }
                Err(Refused::Absent { absent, .. }) => {
                    assert!(off.contains(&absent.feature));
                    assert_eq!(absent.feature.fallback, Fallback::Refuse);
                    refusals += 1;
                }
                Err(Refused::Bad(bad)) => panic!("{bad}"),
            }
        });
    }
    assert!(refusals > 0);
}

#[test]
fn a_receiver_refuses_what_is_off_or_unknown() {
    #[track_caller]
    fn refused(message: &impl Message, off: &[&Feature], at: &str, what: What) {
        let bad = message.incoming(&without(off)).expect_err("took it");
        assert_eq!((bad.at, bad.what), (at, what));
    }
    let off = |feature: &'static Feature| What::Off(feature);
    let (note, finished_off) = (&features::DEF_NOTE, &features::EVENT_FINISHED);
    refused(&def(), &[note], "Def.note", off(note));
    refused(
        &events(),
        &[finished_off],
        "Event.finished",
        off(finished_off),
    );
    let size = &features::SHAPE_SIZE;
    refused(&components(), &[size], "Shape.size", off(size));
    let blue = &features::COLOUR_BLUE;
    refused(&components(), &[blue], "Shape.colour", off(blue));
    refused(&events(), &[blue], "Finished.colours", off(blue));

    // Unknown things, however deep.
    let mut request = components();
    let Some(pb::component::Kind::Driver(driver)) = &mut request.components[0].kind else {
        panic!("the driver");
    };
    driver
        .options
        .get_mut("o")
        .expect("o")
        .__buffa_unknown_fields = unknown();
    refused(&request, &[], "Shape", What::UnknownField(99));
    let request = pb::EventsRequest {
        events: vec![pb::Event {
            kind: Some(coloured(77).into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    refused(&request, &[], "Finished.colours", What::UnknownValue(77));
    let empty = pb::EventsRequest {
        events: vec![pb::Event::default()],
        ..Default::default()
    };
    refused(&empty, &[], "Event.kind", What::NoArm);
    // The sender hears of its own mistake.
    let own = empty.clone().outgoing(&without(&[]));
    assert!(matches!(
        own,
        Err(Refused::Bad(Bad {
            what: What::NoArm,
            ..
        }))
    ));

    // The same through a view.
    let mut part = target();
    if let Some(pb::viewed::__buffa::oneof::log_part::Part::Target(addr)) = &mut part.part {
        addr.__buffa_unknown_fields = unknown();
    }
    let request = pb::LogRequest {
        parts: vec![part],
        ..Default::default()
    };
    let bytes = request.encode_to_vec();
    let view = pb::LogRequestView::decode_view(&bytes).expect("a view");
    refused(&view, &[], "Addr", What::UnknownField(99));
    let target = &features::LOG_TARGET;
    refused(&view, &[target], "LogPart.target", off(target));
}

#[test]
fn a_view_goes_out_like_an_owned_message() {
    let pairs = [("os", "linux"), ("arch", "arm64"), ("cgo", "0")];
    let view = |pairs: &[(&'static str, &'static str)]| pb::AddrView {
        args: pairs.iter().copied().collect(),
        ..Default::default()
    };
    let owned = pb::Addr {
        args: pairs.map(|(k, v)| (k.to_owned(), v.to_owned())).into(),
        ..Default::default()
    };
    let on = without(&[]);
    let mut unsorted = view(&pairs);
    unsorted.outgoing(&on).expect("goes out");
    assert_eq!(unsorted.encode_to_vec(), owned.encode_to_vec());

    let twice = view(&[("a", "1"), ("b", "2"), ("a", "3")]).outgoing(&on);
    let what = What::RepeatedKey;
    let at = "Addr.args";
    assert_eq!(twice, Err(Refused::Bad(Bad { at, what })));
}

#[test]
fn nothing_is_lost_between_the_trees() {
    each_message!(|message| {
        message.__buffa_unknown_fields = unknown();
        let old = <Pb as Newest>::Wire::from(message.clone());
        assert_eq!(old.encode_to_vec(), message.encode_to_vec());
        assert_eq!(Pb::try_from(old).as_ref(), Ok(&message));
    });
    // Unknown values and what is unknown further down.
    let mut finished = coloured(77);
    finished.__buffa_unknown_fields = unknown();
    let deep = pb::Event {
        kind: Some(finished.into()),
        ..Default::default()
    };
    let old = wire::Event::from(deep.clone());
    let Some(wire::event::Kind::Finished(finished)) = &old.kind else {
        panic!("the event");
    };
    assert_eq!(finished.colours.get("a"), Some(&77));
    assert_eq!(pb::Event::try_from(old), Ok(deep));

    let retired = wire::Def {
        pty: Some(false),
        ..Default::default()
    };
    let (at, what) = ("Def.pty", What::Retired);
    assert_eq!(pb::Def::try_from(retired), Err(Bad { at, what }));
}

#[test]
fn the_wire_tree_is_checked_at_a_number() {
    let on = without(&[]);
    #[track_caller]
    fn at(message: &impl Past, number: u32, on: &Features) -> Option<(&'static str, What)> {
        let bad = message.check(number, on).err()?;
        Some((bad.at, bad.what))
    }
    let old = wire::Def {
        pty: Some(true),
        ..Default::default()
    };
    assert_eq!(at(&old, 1, &on), None);
    assert_eq!(at(&old, 4, &on), None);
    assert_eq!(at(&old, 5, &on), Some(("Def.pty", What::NotLive(5))));
    // What a reshape puts in its place has its feature.
    let attached = &features::RUN_ATTACHED;
    let off = without(&[attached]);
    assert_eq!(at(&old, 4, &off), Some(("Def.pty", What::Off(attached))));
    let new = wire::Def {
        terminal: wire::Terminal {
            kind: Some(wire::TERMINAL_KIND_PTY),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    assert_eq!(at(&new, 4, &on), Some(("Def.terminal", What::NotLive(4))));
    assert_eq!(at(&new, 5, &on), None);
    assert_eq!(at(&new, 11, &on), None);
    assert_eq!(
        at(&new, 12, &on),
        Some(("Terminal.kind", What::NotLive(12)))
    );
    assert_eq!(
        at(&new, 5, &off),
        Some(("Def.terminal", What::Off(attached)))
    );

    let log = |colour| wire::LogRequest {
        colour: Some(colour),
        ..Default::default()
    };
    let colour = "LogRequest.colour";
    assert_eq!(at(&log(wire::COLOUR_BLUE), 7, &on), None);
    let early = at(&log(wire::COLOUR_BLUE), 6, &on);
    assert_eq!(early, Some((colour, What::NotLive(6))));
    assert_eq!(at(&log(3), 12, &on), Some((colour, What::UnknownValue(3))));
    let none = wire::EventsRequest {
        events: vec![wire::Event::default()],
        ..Default::default()
    };
    assert_eq!(at(&none, 1, &on), Some(("Event.kind", What::NoArm)));
    let unknown = wire::Def {
        __buffa_unknown_fields: unknown(),
        ..Default::default()
    };
    assert_eq!(at(&unknown, 1, &on), Some(("Def", What::UnknownField(99))));
}

/// An ability is on where the connection has it and the component lists it.
#[test]
fn a_component_has_the_abilities_it_lists() {
    let preflight = &features::DRIVER_PREFLIGHT;
    let why = |features: Features, feature| features.absent(feature).map(|absent| absent.why);
    let of = |connection: Features, implements: &[&str]| {
        let component = connection.of_component(&[preflight], implements);
        component.expect("a good list")
    };
    let on = of(without(&[]), &["driver.preflight"]);
    assert_eq!(why(on.clone(), preflight), None);
    let foreign = why(on, &features::RUNNER_ROUTES);
    assert_eq!(foreign, Some(Why::NotImplemented));
    let unlisted = of(without(&[]), &[]);
    assert!(unlisted.has(&features::DEF_NOTE), "is no ability");
    assert_eq!(why(unlisted, preflight), Some(Why::NotImplemented));
    let old = of(without(&[preflight]), &[]);
    assert_eq!(why(old, preflight), Some(Why::Predates));
    assert_eq!(preflight.side, Side::Plugin);
}

/// `create` fails on each of these, once a session sends it.
#[test]
fn a_bad_list_of_abilities_is_refused() {
    let preflight = &features::DRIVER_PREFLIGHT;
    let two = [preflight, &features::RUNNER_ROUTES];
    let on = without(&[]);
    let refused = |connection: &Features, abilities: &[&'static Feature], implements: &[&str]| {
        let refused = connection.of_component(abilities, implements).map(drop);
        let bad = refused.expect_err("a bad list");
        (bad.to_string(), bad.fault)
    };
    for (implements, says, fault) in [
        (
            &["driver.preflight", "driver.preflight"][..],
            "the ability \"driver.preflight\" is listed twice",
            Fault::Twice,
        ),
        (
            &["driver.preflight", "driver.pre\nflight"],
            "there is no ability \"driver.pre\\nflight\"",
            Fault::Unknown,
        ),
        (&[""], "there is no ability \"\"", Fault::Unknown),
        (
            &["Driver.preflight"],
            "there is no ability \"Driver.preflight\"",
            Fault::Unknown,
        ),
        // Another kind's, the kind itself, and a feature that nobody opts into.
        (
            &["runner.routes"],
            "\"runner.routes\" is no ability of this kind of component",
            Fault::Foreign,
        ),
        (
            &["driver"],
            "\"driver\" is no ability of this kind of component",
            Fault::Foreign,
        ),
        (
            &["def.note"],
            "\"def.note\" is no ability of this kind of component",
            Fault::Foreign,
        ),
    ] {
        let refused = refused(&on, &[preflight], implements);
        assert_eq!(refused, (says.to_owned(), fault));
    }
    for (why, because) in [
        (Why::Predates, "the plugin said that it is older"),
        (Why::OtherPredates, "this heph is older"),
        (
            Why::Differs,
            "this heph and the plugin were built from different source trees",
        ),
        (Why::Switch(Switch::Max), "HEPH_PROTOCOL_MAX turns it off"),
        (Why::LeftOut, "the plugin said that it was built without it"),
    ] {
        let off = Features::new(features::ALL, |f| (f == preflight).then_some(why));
        let (says, fault) = refused(&off, &two, &["driver.preflight"]);
        assert_eq!(fault, Fault::Off(why));
        let off = "the ability \"driver.preflight\" is off on this connection";
        assert_eq!(says, format!("{off}: {because}"));
    }
    // The sender sorts, by bytes. A name that comes back later is out of order, too.
    let both = on.of_component(&two, ["driver.preflight", "runner.routes"]);
    let both = both.expect("a good list");
    assert!(two.iter().all(|ability| both.has(ability)));
    for implements in [
        &["runner.routes", "driver.preflight"][..],
        &["driver.preflight", "runner.routes", "driver.preflight"],
    ] {
        let (says, fault) = refused(&on, &two, implements);
        assert_eq!(fault, Fault::Unsorted);
        assert_eq!(
            says,
            "the ability \"driver.preflight\" is not listed in its order"
        );
    }
}

/// Both walks run on every message, so they must cost nothing but the walk.
#[test]
fn a_check_does_not_allocate() {
    let off = without(&[
        &features::DEF_NOTE,
        &features::EVENT_FINISHED,
        &features::COLOUR_BLUE,
        &features::LOG_TARGET,
        &features::ARTIFACT_LOCAL_PATH,
    ]);
    each_message!(|message| {
        let (count, sent) = allocations(|| {
            message.outgoing(&off)?;
            message.incoming(&off).map_err(Refused::from)
        });
        assert_eq!(
            (count, sent),
            (0, Ok(())),
            "{}",
            std::any::type_name::<Pb>()
        );
    });
    let bytes = log().encode_to_vec();
    let mut view = pb::LogRequestView::decode_view(&bytes).expect("a view");
    let (count, sent) = allocations(|| view.outgoing(&off));
    assert_eq!((count, sent), (0, Ok(())));
    let text = view
        .parts
        .iter()
        .all(|p| matches!(p.part, Some(Part::Text(_))));
    assert!(text && view.parts.len() == 1);
}
