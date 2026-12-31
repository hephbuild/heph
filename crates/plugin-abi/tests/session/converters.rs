//! What a session does when a converter is wrong, and that it runs no converter when the other side
//! needs none.
//!
//! The ops are the toy's. Each has a [`Way`] of this test around the real one.

use super::features::NEWEST;
use super::numbers::{Noted, Older, all, raw, told};
use super::reshapes::{DriverParseReply, DriverParseRequest, DriverPreflightRequest};
use super::reshapes::{ExecutorResultReply, ExecutorResultRequest};
use super::session::{Schema, Session, error};
use super::setup::{Nothing, Objects, SCHEMA, allocations, block_on, connect, line_at, line_of};
use super::{pb, wire};
use anyhow::{anyhow, ensure};
use buffa::{DecodeError, DecodeOptions, Message as _, SizeCache};
use plugin_abi::codec::{Bad, Newest, Past};
use plugin_abi::feature::Features;
use plugin_abi::link;
use plugin_abi::op::{self, Arrived as _, Encoded, Op, Owned, Remote as _, RequestOut};
use plugin_abi::op::{Starts as _, Viewed, WithRefs};
use plugin_abi::positions::Refs as _;
use plugin_abi::reshape::Direction::{self, Down, Up};
use plugin_abi::reshape::{Carried, Same, Steps, Way};
use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

thread_local!(static RAN: RefCell<Vec<(Direction, u32)>> = const { RefCell::new(Vec::new()) });

fn run(direction: Direction, number: u32) {
    RAN.with_borrow_mut(|ran| ran.push((direction, number)));
}

/// The steps of the ways below that ran on this thread since the last call of this function.
fn ran() -> Vec<(Direction, u32)> {
    RAN.take()
}

/// `W`, and records each step in `RAN`.
struct Counted<W>(PhantomData<W>);
impl<M: Newest, W: Way<M>> Way<M> for Counted<W> {
    type Carried = W::Carried;
    const STEPS: Steps<W::Carried> = Steps {
        up: |m, number, hop| {
            run(Up, number);
            (W::STEPS.up)(m, number, hop)
        },
        down: |m, number, hop| {
            run(Down, number);
            (W::STEPS.down)(m, number, hop)
        },
        ..W::STEPS
    };
}

/// `W`, but no `up` converts anything.
struct Forgotten<W>(PhantomData<W>);
impl<M: Newest, W: Way<M>> Way<M> for Forgotten<W> {
    type Carried = W::Carried;
    const STEPS: Steps<W::Carried> = Steps {
        up: |_, number, _| {
            run(Up, number);
            Ok(())
        },
        ..W::STEPS
    };
}

thread_local!(static PANICS: Cell<bool> = const { Cell::new(false) });

/// `W`, but the next step panics if `PANICS` is set. That step clears `PANICS`, so the later ones run.
struct Panicking<W>(PhantomData<W>);
impl<M: Newest, W: Way<M>> Way<M> for Panicking<W> {
    type Carried = W::Carried;
    const STEPS: Steps<W::Carried> = Steps {
        up: |m, number, hop| {
            run(Up, number);
            assert!(!PANICS.take(), "a bug in a converter");
            (W::STEPS.up)(m, number, hop)
        },
        down: |m, number, hop| {
            run(Down, number);
            assert!(!PANICS.take(), "a bug in a converter");
            (W::STEPS.down)(m, number, hop)
        },
        ..W::STEPS
    };
}

trait WithDef {
    fn def(&mut self) -> &mut wire::Def;
}

impl WithDef for wire::ParseReply {
    fn def(&mut self) -> &mut wire::Def {
        self.def.get_or_insert_default()
    }
}

impl WithDef for wire::PreflightRequest {
    fn def(&mut self) -> &mut wire::Def {
        self.def.get_or_insert_default()
    }
}

/// `W`, but the step from 12 to 11 also leaves the new field set after it converts.
struct Left<W>(PhantomData<W>);
impl<M: Newest, W: Way<M, Carried: WithDef>> Way<M> for Left<W> {
    type Carried = W::Carried;
    const STEPS: Steps<W::Carried> = Steps {
        down: |m, number, hop| {
            run(Down, number);
            (W::STEPS.down)(m, number, hop)?;
            if number == 12 {
                m.def().terminal.get_or_insert_default().pty = Some(true);
            }
            Ok(())
        },
        ..W::STEPS
    };
}

/// `driver.parse`, with these ways of its request and its reply.
struct Parse<Q, A>(PhantomData<(Q, A)>);
impl<Q: Way<pb::ParseRequest>, A: Way<pb::ParseReply>> Op<Session> for Parse<Q, A> {
    const ID: u32 = 2;
    const NAME: &'static str = "driver.parse";
    type Request = WithRefs<Owned<pb::ParseRequest, Q>>;
    type Reply = Owned<pb::ParseReply, A>;
}

/// `driver.preflight`, with this way of its request.
struct Preflight<Q>(PhantomData<Q>);
impl<Q: Way<pb::PreflightRequest>> Op<Session> for Preflight<Q> {
    const ID: u32 = 12;
    const NAME: &'static str = "driver.preflight";
    type Request = Owned<pb::PreflightRequest, Q>;
    type Reply = Owned<pb::PreflightReply>;
}

/// `executor.result`, with these ways of its request and its reply.
struct Results<Q, A>(PhantomData<(Q, A)>);
impl<Q: Way<pb::ResultRequest>, A: Way<pb::ResultReply>> Op<Session> for Results<Q, A> {
    const ID: u32 = 10;
    const NAME: &'static str = "executor.result";
    type Request = Viewed<pb::ResultRequest, Q>;
    type Reply = WithRefs<Viewed<pb::ResultReply, A>>;
}

/// The error of an op that a peer at `number` answers with `reply` and `refs` references. It also
/// checks that these references have ended.
fn refused_reply<O: Op<Session>>(number: u32, reply: &impl buffa::Message, refs: usize) -> String
where
    RequestOut<'static, O, Session>: Default,
{
    let objects = Arc::new(Objects::default());
    let older = Older {
        objects: objects.clone(),
        answer: reply.encode_to_vec(),
        refs,
        got: Noted::default(),
    };
    let connection = connect(Arc::new(older), Arc::new(Nothing));
    let remote = line_at(number).root(connection.peer());
    let reply = block_on(remote.start::<O>(Default::default()));
    let error = reply.map(drop).expect_err("the converter is wrong");
    assert_eq!((objects.held(), connection.live_objects()), (0, 0));
    format!("{error:#}")
}

/// An `up` leaves the old field where it was. The error names the two numbers of that step and does
/// not blame the peer. No later converter gets the message.
#[test]
fn forgotten_up_is_refused() {
    let wrong = "the conversion went wrong:";

    // In a request, before it is served.
    type Asked = Parse<Forgotten<DriverParseRequest>, DriverParseReply>;
    let objects = Objects::default();
    let root = line_at(11).serve(|arrived| {
        arrived.start::<Asked>(|_, _, reply| reply.with(async { Err(anyhow!("it was served")) }))
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let request = wire::ParseRequest {
        executor: Some(0),
        ..Default::default()
    };
    let (data, refs) = (request.encode_to_vec(), raw(&objects, 1));
    let error = told(block_on(connection.peer().start(Asked::ID, &data, refs)));
    assert_eq!(
        error.map(drop).expect_err("the converter is wrong"),
        format!(
            "the request of driver.parse: driver.parse: from protocol 11 to 12: {wrong} \
             ParseRequest.executor is set, but protocol 12 does not have it"
        )
    );
    assert_eq!((objects.held(), connection.live_objects()), (0, 0));
    assert_eq!(ran(), [(Up, 12)]);

    // In a reply, at the first of two reshapes and at the last.
    type Told = Parse<DriverParseRequest, Forgotten<DriverParseReply>>;
    let parsed = |def: wire::Def| wire::ParseReply {
        def: def.into(),
        ..Default::default()
    };
    let old = wire::Def {
        pty: Some(true),
        ..Default::default()
    };
    assert_eq!(
        refused_reply::<Told>(4, &parsed(old), 0),
        format!(
            "the reply of driver.parse: driver.parse: from protocol 4 to 5: {wrong} \
             Def.pty is set, but protocol 5 does not have it"
        )
    );
    assert_eq!(ran(), [(Up, 5)]);
    let terminal = wire::Terminal {
        kind: Some(wire::TERMINAL_KIND_PTY),
        ..Default::default()
    };
    let old = wire::Def {
        terminal: terminal.into(),
        ..Default::default()
    };
    assert_eq!(
        refused_reply::<Told>(11, &parsed(old), 0),
        format!(
            "the reply of driver.parse: driver.parse: from protocol 11 to 12: {wrong} \
             Terminal.kind is set, but protocol 12 does not have it"
        )
    );
    assert_eq!(ran(), [(Up, 12)]);

    // In a reply that is read as a view, without a copy, and has a reference.
    type Found = Results<ExecutorResultRequest, Forgotten<ExecutorResultReply>>;
    let artifact = wire::Artifact {
        content: Some(0),
        path: Some("/a/path".into()),
        ..Default::default()
    };
    let old = wire::ResultReply {
        artifacts: vec![artifact],
        ..Default::default()
    };
    assert_eq!(
        refused_reply::<Found>(11, &old, 1),
        format!(
            "the reply of executor.result: executor.result: from protocol 11 to 12: {wrong} \
             Artifact.path is set, but protocol 12 does not have it"
        )
    );
    assert_eq!(ran(), [(Up, 12)]);
}

/// A panic of a converter ends its op and nothing else. The next op on the connection is answered, and
/// the references of the message are released.
#[test]
fn a_converter_that_panics_fails_its_op_only() {
    type Ends<'a> = Box<dyn FnMut() -> Result<(), String> + 'a>;
    let ends = |says: &str, step, mut op: Ends<'_>| {
        PANICS.set(true);
        let error = op().expect_err("the converter panics");
        assert_eq!(error, says);
        assert!(!PANICS.get(), "it was the converter");
        assert_eq!(ran(), [(step, 12)]);
        op().expect("the next one is answered");
        assert_eq!(ran(), [(step, 12)]);
    };
    // The caller of the op gets an error, and no panic.
    let returns = |op: &dyn Fn() -> anyhow::Result<()>| {
        let ended = catch_unwind(AssertUnwindSafe(op)).unwrap_or_else(|panic| {
            let text = panic.downcast_ref::<&str>().expect("a text");
            Err(anyhow!("it unwinds: {text}"))
        });
        ended.map_err(|why| format!("{why:#}"))
    };

    // On a request that arrives, before it is served.
    type Asked = Parse<Panicking<DriverParseRequest>, DriverParseReply>;
    let objects = Objects::default();
    let root = line_at(11).serve(|arrived| {
        arrived.start::<Asked>(|_, _, reply| reply.with(async { Ok(pb::ParseReply::default()) }))
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let request = wire::ParseRequest {
        executor: Some(0),
        ..Default::default()
    };
    let arrives = Box::new(|| {
        let (data, refs) = (request.encode_to_vec(), raw(&objects, 1));
        let reply = told(block_on(connection.peer().start(Asked::ID, &data, refs)));
        assert_eq!((objects.held(), connection.live_objects()), (0, 0));
        reply.map(drop)
    });
    ends("a bug in a converter", Up, arrives);

    // On a request that this side sends, with a reference of this side. The request never leaves.
    let got = Noted::default();
    let older = Older {
        objects: Arc::default(),
        answer: Vec::new(),
        refs: 0,
        got: got.clone(),
    };
    let connection = connect(Arc::new(older), Arc::new(Nothing));
    let line = line_at(11);
    let (remote, objects) = (line.root(connection.peer()), Objects::default());
    let leaves = Box::new(|| {
        let request = || pb::ParseRequest {
            asker: pb::Asker::default().with_executor(0).into(),
            ..Default::default()
        };
        let ask = || remote.start::<Asked>((request(), objects.refs(&line, 1)));
        let reply = returns(&|| block_on(ask()).map(drop));
        assert_eq!((objects.held(), connection.live_objects()), (0, 0));
        reply
    });
    ends("sending driver.parse: a bug in a converter", Down, leaves);
    assert_eq!(all(&got).len(), 1);

    // On a reply, with a reference of the peer.
    type Found = Results<ExecutorResultRequest, Panicking<ExecutorResultReply>>;
    let artifact = wire::Artifact {
        content: Some(0),
        path: Some("/a/path".into()),
        ..Default::default()
    };
    let old = wire::ResultReply {
        artifacts: vec![artifact],
        ..Default::default()
    };
    let objects = Arc::new(Objects::default());
    let older = Older {
        objects: objects.clone(),
        answer: old.encode_to_vec(),
        refs: 1,
        got: Noted::default(),
    };
    let connection = connect(Arc::new(older), Arc::new(Nothing));
    let remote = line_at(11).root(connection.peer());
    let says = "the reply of executor.result: a bug in a converter";
    let started = || block_on(remote.start::<Found>(Default::default())).map(drop);
    let called = || remote.call::<Found>(Default::default()).map(drop);
    for asked in [&started as &dyn Fn() -> anyhow::Result<()>, &called] {
        let answered = Box::new(|| {
            let reply = returns(asked);
            assert_eq!((objects.held(), connection.live_objects()), (0, 0));
            reply
        });
        ends(says, Up, answered);
    }

    // On a reply that the schema states, so nothing crosses the link.
    let says = "reading the stated reply of executor.result: a bug in a converter";
    let read = || op::stated::<Found, Session>(b"", remote.terms()).map(drop);
    ends(says, Up, Box::new(|| returns(&read)));

    // On the error of an op, which the schema reads.
    let connection = connect(Arc::new(Fails), Arc::new(Nothing));
    let remote = line_of(&PANICKING, 11).root(connection.peer());
    let says = "the error of executor.result: a bug in a converter";
    let started = || block_on(remote.start::<Found>(Default::default())).map(drop);
    let called = || remote.call::<Found>(Default::default()).map(drop);
    for asked in [&started as &dyn Fn() -> anyhow::Result<()>, &called] {
        let answered = Box::new(|| match returns(asked) {
            Err(why) if why == "as the peer said" => Ok(()),
            other => other,
        });
        ends(says, Up, answered);
    }
}

/// The toy's schema, with a `read_error` that panics as [`Panicking`] does.
static PANICKING: Schema = Schema {
    read_error: |data, features| {
        run(Up, 12);
        assert!(!PANICS.take(), "a bug in a converter");
        (SCHEMA.read_error)(data, features)
    },
    ..SCHEMA
};

/// Answers each op with an error.
struct Fails;
impl link::Object for Fails {
    fn call(&self, _: u32, _: link::Request<'_>, _: link::Peer) -> link::Outcome {
        let error = error::write_text::<pb::Error>("as the peer said");
        let message = link::Message::new(error, link::Refs::default());
        Err(link::Refusal::Error(message))
    }

    fn start(self: Arc<Self>, op: u32, sent: link::Request<'_>, cx: &link::Start) -> link::Started {
        link::Started::Ready(self.call(op, sent, cx.peer()))
    }
}

fn with_terminal() -> pb::Def {
    pb::Def {
        terminal: pb::Terminal::default().with_pty(true).into(),
        ..Default::default()
    }
}

/// What a peer at number 4 gets as the reply of `driver.parse`.
fn parsed_at_4<A: Way<pb::ParseReply>>() -> Result<Option<bool>, String> {
    let root = line_at(4).serve(|arrived| {
        arrived.start::<Parse<DriverParseRequest, A>>(|_, _, reply| {
            reply.with(async {
                Ok(pb::ParseReply {
                    def: with_terminal().into(),
                    ..Default::default()
                })
            })
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let reply = told(block_on(connection.peer().start(
        2,
        &[],
        link::Refs::none(),
    )))?;
    let reply = wire::ParseReply::decode_from_slice(&reply.data);
    Ok(reply.map_err(|bad| bad.to_string())?.def.pty)
}

/// The result of `driver.preflight`, and the requests that a peer at number 4 got: none, if the request
/// was not sent.
fn preflight_at_4<Q: Way<pb::PreflightRequest>>() -> (anyhow::Result<()>, Vec<Option<bool>>) {
    let got = Noted::default();
    let older = Older {
        objects: Arc::default(),
        answer: Vec::new(),
        refs: 0,
        got: got.clone(),
    };
    let connection = connect(Arc::new(older), Arc::new(Nothing));
    let request = pb::PreflightRequest {
        def: with_terminal().into(),
        ..Default::default()
    };
    let remote = line_at(4).root(connection.peer());
    let sent = block_on(remote.start::<Preflight<Q>>(request)).map(drop);
    let got = all(&got).into_iter().map(|(op, data)| {
        assert_eq!(op, 12);
        let request = wire::PreflightRequest::decode_from_slice(&data).expect("a message");
        request.def.pty
    });
    (sent, got.collect())
}

/// A `down` leaves a newer value in the message. The message passes two reshapes, and the older one
/// would silently remove that value with the message around it. So the check after the newer reshape
/// must report it.
#[test]
fn newer_value_stops_at_its_hop() {
    let stopped = "from protocol 12 to 11: the conversion went wrong: \
                   Terminal.pty is set, but protocol 11 does not have it";

    assert_eq!(parsed_at_4::<Counted<DriverParseReply>>(), Ok(Some(true)));
    assert_eq!(ran(), [(Down, 12), (Down, 5)]);
    let error = parsed_at_4::<Left<DriverParseReply>>().expect_err("the converter is wrong");
    let of = "the reply of driver.parse: driver.parse";
    assert_eq!(error, format!("{of}: {stopped}"));
    assert_eq!(ran(), [(Down, 12)]);

    let (sent, got) = preflight_at_4::<Counted<DriverPreflightRequest>>();
    sent.expect("it is sent");
    assert_eq!(got, [Some(true)]);
    assert_eq!(ran(), [(Down, 12), (Down, 5)]);
    let (sent, got) = preflight_at_4::<Left<DriverPreflightRequest>>();
    let error = sent.expect_err("the converter is wrong");
    let of = "sending driver.preflight: driver.preflight";
    assert_eq!(format!("{error:#}"), format!("{of}: {stopped}"));
    assert_eq!(got, []);
    assert_eq!(ran(), [(Down, 12)]);
}

/// A way of which no step can run, because nobody can make its message. Only its constants can be
/// used.
enum Unused {}
enum Never {}

macro_rules! never {
    ($($message:ident)+) => {$(
        impl From<pb::$message> for Never {
            fn from(_: pb::$message) -> Self {
                unreachable!("a message is converted")
            }
        }

        impl TryFrom<Never> for pb::$message {
            type Error = Bad;
            fn try_from(never: Never) -> Result<Self, Bad> {
                match never {}
            }
        }

        impl Way<pb::$message> for Unused {
            type Carried = Never;
            const STEPS: Steps<Never> = Steps {
                reshapes: &[12],
                ..Steps::none("unused")
            };
        }
    )+};
}

never!(ParseRequest ParseReply ResultRequest ResultReply);

impl Past for Never {
    fn check(&self, _: u32, _: &Features) -> Result<(), Bad> {
        match *self {}
    }
}

impl Carried for Never {
    #[expect(clippy::unreachable, reason = "the test is that nothing gets here")]
    fn read(_: u32, _: &[u8], _: &DecodeOptions) -> Result<Self, DecodeError> {
        unreachable!("a message is read for a converter")
    }

    fn size(&self, _: &mut SizeCache) -> u32 {
        match *self {}
    }

    fn write(&self, _: &mut SizeCache, _: &mut Vec<u8>) {
        match *self {}
    }
}

/// How often the second of two calls allocates, and the steps that it runs. The first call makes the
/// thread's buffer, so it does not count.
fn second(call: impl Fn()) -> (usize, Vec<(Direction, u32)>) {
    call();
    // With this capacity, recording a step does not allocate.
    RAN.replace(Vec::with_capacity(8));
    let (count, ()) = allocations(call);
    (count, ran())
}

fn address() -> pb::Addr {
    pb::Addr::default()
        .with_package("a/package")
        .with_name("name")
}

/// The cost ([`second`]) of `driver.parse`, there and back. Its messages are owned.
fn parse<Q: Way<pb::ParseRequest>, A: Way<pb::ParseReply>>(
    number: u32,
) -> (usize, Vec<(Direction, u32)>) {
    let parsed = || {
        let mut def = with_terminal().with_hash("a hash");
        def.labels.insert("a label".into(), "its value".into());
        pb::ParseReply {
            def: def.into(),
            ..Default::default()
        }
    };
    let line = line_at(number);
    let root = line.serve(move |arrived| {
        arrived.start::<Parse<Q, A>>(|(request, mut refs), _, reply| {
            reply.with(async move {
                ensure!(request.addr == address().into(), "another address");
                refs.take(request.asker.executor)?;
                Ok(parsed())
            })
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let (driver, objects) = (line.root(connection.peer()), Objects::default());
    let cost = second(|| {
        let request = pb::ParseRequest {
            addr: address().into(),
            asker: pb::Asker::default().with_executor(0).into(),
            ..Default::default()
        };
        let sent = driver.start::<Parse<Q, A>>((request, objects.refs(&line, 1)));
        assert_eq!(block_on(sent).expect("a reply"), parsed());
    });
    assert_eq!((objects.held(), connection.live_objects()), (0, 0));
    cost
}

/// The cost ([`second`]) of `executor.result`, there and back. Its messages are views.
fn results<Q: Way<pb::ResultRequest>, A: Way<pb::ResultReply>>(
    number: u32,
) -> (usize, Vec<(Direction, u32)>) {
    let objects = Arc::new(Objects::default());
    let line = line_at(number);
    let served = objects.clone();
    let root = line.serve(move |arrived| {
        arrived.start::<Results<Q, A>>(|request, cx, reply| {
            let artifacts = [(0, "/a/path"), (1, "/another")].map(|(content, path)| {
                let file = pb::LocalFileView {
                    path: Some(path),
                    ..Default::default()
                };
                pb::ArtifactView {
                    name: request.outputs.first().copied(),
                    content: Some(content),
                    file: file.into(),
                    ..Default::default()
                }
            });
            let artifacts = pb::ResultReplyView {
                artifacts: Vec::from(artifacts).into(),
                ..Default::default()
            };
            let encoded = Encoded::of(artifacts, cx.terms());
            let refs = served.refs(cx.line(), 2);
            reply.with(async move { Ok((encoded?, refs)) })
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let deps = line.root(connection.peer());
    let cost = second(|| {
        let request = pb::ResultRequestView {
            outputs: vec!["an output"].into(),
            ..Default::default()
        };
        let sent = deps.start::<Results<Q, A>>(request);
        let (reply, refs) = block_on(sent).expect("a reply");
        let last = reply.artifacts().last().expect("two");
        assert_eq!(
            (last.name, last.file.path),
            (Some("an output"), Some("/another"))
        );
        assert_eq!((last.content, refs.len()), (Some(1), 2));
    });
    assert_eq!((objects.held(), connection.live_objects()), (0, 0));
    cost
}

/// From the number of the last reshape on, an op with converters costs the same as one without. No
/// converter runs, and a whole call allocates the same on both sides. No step of [`Unused`] can run at
/// all, so no converter code can take a lock either.
#[test]
fn newest_runs_no_converter() {
    let parses = parse::<Counted<DriverParseRequest>, Counted<DriverParseReply>>;
    let finds = results::<Counted<ExecutorResultRequest>, Counted<ExecutorResultReply>>;
    for number in 12..=NEWEST {
        let plain = parse::<Same, Same>(number);
        assert_eq!(parses(number), (plain.0, vec![]), "at {number}");
        assert_eq!(parse::<Unused, Unused>(number), plain, "at {number}");

        let plain = results::<Same, Same>(number);
        assert_eq!(finds(number), (plain.0, vec![]), "at {number}");
        assert_eq!(results::<Unused, Unused>(number), plain, "at {number}");
    }
    // One number earlier, both sides convert both messages of each op. This proves that the
    // measurement sees a converter.
    let [parsed, found] = [parses, finds].map(|call| (call(11), call(12)));
    for ((count, ran), (newest, _)) in [parsed, found] {
        assert_eq!(ran, [(Down, 12), (Up, 12), (Down, 12), (Up, 12)]);
        assert!(count > newest, "{count} at 11, {newest} at 12");
    }
}
