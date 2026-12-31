//! Every reference is ended once, by whoever holds it, whatever fails.

use super::ops::driver::op::Parse;
use super::ops::executor::op::{NoteDep, Result as Results};
use super::ops::plugin::op::Create;
use super::ops::{artifact, executor};
use super::session::{Cx, Limits, Line, Own, Refs, Remote, error};
use super::setup::{Nothing, Objects, block_on, connect, line, line_with, without};
use super::{features, pb};
use buffa::Message as _;
use plugin_abi::codec::{Bad, What};
use plugin_abi::link::{self, Connection, Failure, Message, Object, Ref};
use plugin_abi::op::{Arrived as _, Encoded, Remote as _, Starts as _};
use plugin_abi::positions::Refs as _;
use std::sync::Arc;

fn parse(executor: u32) -> pb::ParseRequest {
    asked_by(Some(executor))
}

fn asked_by(executor: Option<u32>) -> pb::ParseRequest {
    let asker = pb::Asker {
        executor,
        ..Default::default()
    };
    pb::ParseRequest {
        asker: asker.into(),
        ..Default::default()
    }
}

fn components(objects: &[u32]) -> pb::CreateReply {
    let component = |object: &u32| {
        let mut component = pb::Component::default().with_object(*object);
        component.kind = Some(pb::HookDecl::default().into());
        component
    };
    pb::CreateReply {
        components: objects.iter().map(component).collect(),
        ..Default::default()
    }
}

/// A plugin whose root answers `driver.parse` with `serve`.
fn parser(
    line: &Line,
    serve: fn(pb::ParseRequest, Refs, Cx) -> anyhow::Result<pb::ParseReply>,
) -> (Connection, Remote) {
    let root = line.serve(move |arrived| {
        arrived.start::<Parse>(|(request, refs), cx, reply| {
            reply.with(async move { serve(request, refs, cx) })
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let remote = line.root(connection.peer());
    (connection, remote)
}

#[test]
fn a_served_object_is_called_and_ended() {
    let artifacts = Arc::new(Objects::default());
    let held = artifacts.clone();
    let root = line().serve(move |arrived| {
        let artifacts = held.clone();
        arrived.start::<Results>(|_, cx, reply| {
            reply.with(async move {
                let content = artifacts.serving(cx.line(), |arrived| {
                    arrived.start::<artifact::op::Read>(|_, _, reply| {
                        reply.with(async { Ok(b"content"[..].into()) })
                    })
                });
                let artifact = pb::ArtifactView {
                    content: Some(0),
                    ..Default::default()
                };
                let reply = pb::ResultReplyView {
                    artifacts: vec![artifact].into(),
                    ..Default::default()
                };
                Ok((Encoded::of(reply, cx.terms())?, content.into()))
            })
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let deps = executor::Handle::new(line().root(connection.peer()));

    let result = block_on(deps.result(pb::ResultRequestView::default()));
    let (reply, mut refs) = result.expect("a reply");
    assert_eq!(artifacts.held(), 1);
    let position = reply.artifacts().iter().next().and_then(|a| a.content);
    let content = artifact::Handle::new(refs.take(position).expect("the content"));
    refs.take(position).expect_err("it is taken");
    let read = block_on(content.read(pb::ReadRequest::default())).expect("its bytes");
    assert_eq!(&read[..], b"content");
    drop((reply, refs));
    assert_eq!(artifacts.held(), 1);
    drop(content);
    assert_eq!(artifacts.held(), 0);

    // First nobody takes the reference of the reply, then nobody waits for the reply.
    drop(block_on(deps.result(pb::ResultRequestView::default())));
    assert_eq!(artifacts.held(), 0);
    drop(deps.result(pb::ResultRequestView::default()));
    assert_eq!(artifacts.held(), 0);
}

/// Payloads that do not fit their references, sent by a peer that checks nothing. Each row holds
/// the positions that the payload names, the number of references, and the error.
const MISFITS: [(&[u32], usize, What); 5] = [
    (&[0, 2], 2, What::NoReference(2)),
    (&[0, 1], 0, What::NoReference(1)),
    (&[1, 1], 2, What::SharedReference(1)),
    (&[0], 3, What::UnnamedReference(1)),
    (&[], 1, What::UnnamedReference(0)),
];

/// Serves nothing. [`Objects`] counts it as held while it lives.
struct Raw {
    _held: Own,
}
impl Object for Raw {}

fn raw(objects: &Objects, count: usize) -> link::Refs {
    let object = |_| {
        let _held = objects.own(&line());
        Ref::Local(Arc::new(Raw { _held }))
    };
    (0..count).map(object).collect()
}

#[test]
fn reference_positions_of_a_reply() {
    /// Answers every request with these bytes and this many references.
    struct Hostile(Arc<Objects>, Vec<u8>, usize);
    impl Object for Hostile {
        fn call(&self, _: u32, _: link::Request<'_>, _: link::Peer) -> link::Outcome {
            Ok(Message::new(self.1.clone(), raw(&self.0, self.2)))
        }
        fn start(self: Arc<Self>, _: u32, _: link::Request<'_>, _: &link::Start) -> link::Started {
            link::Started::Ready(Ok(Message::new(self.1.clone(), raw(&self.0, self.2))))
        }
    }
    let objects = Arc::new(Objects::default());
    for (named, count, what) in MISFITS {
        let bytes = components(named).encode_to_vec();
        let root = Arc::new(Hostile(objects.clone(), bytes, count));
        let connection = connect(root, Arc::new(Nothing));
        let remote = line().root(connection.peer());
        let reply = block_on(remote.start::<Create>(pb::CreateRequest::default()));
        let error = reply.expect_err("it has to be refused");
        assert_eq!(
            error.downcast_ref::<Bad>().map(|bad| &bad.what),
            Some(&what)
        );
        assert_eq!(objects.held(), 0, "{named:?} of {count}");
        drop(connection);
        assert_eq!(objects.held(), 0);
    }
    // Two replies that can name no reference: the raw bytes of `Read`, and the reply of a `call`.
    let root = Arc::new(Hostile(objects.clone(), Vec::new(), 2));
    let connection = connect(root, Arc::new(Nothing));
    let remote = line().root(connection.peer());
    block_on(remote.start::<artifact::op::Read>(pb::ReadRequest::default())).expect_err("raw");
    let noted = remote.call::<NoteDep>(pb::NoteDepRequestView::default());
    noted.expect_err("a message without references");
    assert_eq!(objects.held(), 0);
}

#[test]
fn reference_positions_of_a_request() {
    let (connection, _) = parser(&line(), |_, _, _| panic!("it has to be refused"));
    let objects = Objects::default();
    for (executor, count, what) in [
        (Some(1), 1, "names the reference 1, which there is not"),
        (Some(0), 2, "has a reference 1, which no field names"),
        (None, 1, "has a reference 0, which no field names"),
    ] {
        let refs = raw(&objects, count);
        let request = asked_by(executor).encode_to_vec();
        let reply = connection.peer().start(2, &request, refs);
        let Err(Failure::Error(error)) = block_on(reply) else {
            panic!("it has to be refused");
        };
        let error = error::read::<pb::Error>(&error.data, &without(&[]));
        let error = format!("{error:#}");
        assert!(
            error.starts_with("the request of driver.parse: "),
            "{error}"
        );
        assert!(error.contains(what), "{error}");
        assert_eq!((objects.held(), connection.live_objects()), (0, 0));
    }
}

/// Each way a request can fail, one after the other. Its references end with it.
#[test]
fn a_failed_request_ends_its_references() {
    let objects = Objects::default();
    let refs = |count| objects.refs(&line(), count);

    let (connection, remote) = parser(&line(), |_, _, _| Ok(pb::ParseReply::default()));
    // Never sent, because the payload does not fit its references.
    let sent = remote.start::<Parse>((parse(1), refs(1)));
    assert_eq!(objects.held(), 0);
    block_on(sent).expect_err("a misfit");
    // Served, but the method took no reference.
    block_on(remote.start::<Parse>((parse(0), refs(1)))).expect("a reply");
    assert_eq!(objects.held(), 0);
    // Never polled.
    drop(remote.start::<Parse>((parse(0), refs(1))));
    assert_eq!(objects.held(), 0);
    // `driver.parse` has to be started, but it arrives as a call.
    let called = connection.peer().call(2, &[], raw(&objects, 1));
    assert!(matches!(called, Err(Failure::NoSuchOp)), "{called:?}");
    assert_eq!(objects.held(), 0);

    let (_failing, remote) = parser(&line(), |_, _, _| anyhow::bail!("it does not parse"));
    let failed = block_on(remote.start::<Parse>((parse(0), refs(1))));
    assert_eq!(
        failed.expect_err("an error").to_string(),
        "it does not parse"
    );
    assert_eq!(objects.held(), 0);

    let (_panicking, remote) = parser(&line(), |_, _, _| panic!("a bug"));
    let failed = block_on(remote.start::<Parse>((parse(0), refs(1))));
    assert_eq!(failed.expect_err("an error").to_string(), "a bug");
    assert_eq!(objects.held(), 0);

    // Too many references, first for the sender, then for the receiver.
    let few = Limits {
        references: 0,
        ..Default::default()
    };
    let (strictly, _) = parser(&line_with(&[], &few), |_, _, _| {
        Ok(pb::ParseReply::default())
    });
    let strict = line_with(&[], &few).root(strictly.peer());
    block_on(strict.start::<Parse>((parse(0), refs(1)))).expect_err("too many to send");
    let lax = line().root(strictly.peer());
    block_on(lax.start::<Parse>((parse(0), refs(1)))).expect_err("too many to take");
    assert_eq!(objects.held(), 0);

    // The connection is closed.
    drop(connection);
    drop(strictly);
    block_on(lax.start::<Parse>((parse(0), refs(1)))).expect_err("it is closed");
    assert_eq!(objects.held(), 0);
}

/// A component whose feature is off is left out of the reply, and its object ends. The object after
/// it moves up one position.
#[test]
fn a_dropped_field_ends_its_reference() {
    let objects = Arc::new(Objects::default());
    let held = objects.clone();
    let off = [&features::HOOK];
    let root = line_with(&off, &Limits::default()).serve(move |arrived| {
        let objects = held.clone();
        arrived.start::<Create>(|_, cx, reply| {
            let mut created = components(&[0, 1]);
            if let Some(last) = created.components.last_mut() {
                last.kind = Some(pb::RunnerDecl::default().into());
            }
            reply.with(async move { Ok((created, objects.refs(cx.line(), 2))) })
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let remote = line().root(connection.peer());
    let created = block_on(remote.start::<Create>(pb::CreateRequest::default()));
    let (reply, refs) = created.expect("a reply");
    let positions: Vec<_> = reply.components.iter().map(|c| c.object).collect();
    assert_eq!((positions, refs.len()), (vec![Some(0)], 1));
    assert_eq!(objects.held(), 1);
    drop(refs);
    assert_eq!(objects.held(), 0);
}

/// An object that is given back to the side it came from is that side's own object again, and ends
/// once.
#[test]
fn an_object_comes_back() {
    let objects = Arc::new(Objects::default());
    let own = objects.own(&line());
    let (given, was) = (own.clone(), own.clone());
    let root = line().serve(move |arrived| {
        let (given, was) = (given.clone(), was.clone());
        match arrived.op() {
            1 => arrived.start::<Create>(|_, _, reply| {
                reply.with(async move { Ok((components(&[0]), given.into())) })
            }),
            _ => arrived.start::<Parse>(|(request, mut refs), _, reply| {
                reply.with(async move {
                    let own = refs.take_own(request.asker.executor)?;
                    anyhow::ensure!(own.is(&was), "another object");
                    let again = refs.take_own(request.asker.executor);
                    again.expect_err("it is taken");
                    Ok(pb::ParseReply::default())
                })
            }),
        }
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let remote = line().root(connection.peer());
    let created = block_on(remote.start::<Create>(pb::CreateRequest::default()));
    let (_, mut refs) = created.expect("a reply");
    refs.take_own(Some(0)).expect_err("it is not heph's");
    let (_, mut refs) =
        block_on(remote.start::<Create>(pb::CreateRequest::default())).expect("one");
    let object = refs.take(Some(0)).expect("an object");
    let mut back = Refs::default();
    assert_eq!(back.give_back(object).expect("an object"), 0);
    block_on(remote.start::<Parse>((parse(0), back))).expect("it is the same object");

    // The root is not a reference, so it cannot be given back.
    let root = line().root(connection.peer());
    Refs::default().give_back(root).expect_err("the root");
    // An object of another connection is not sent, and it ends on its own connection.
    let (_, mut refs) =
        block_on(remote.start::<Create>(pb::CreateRequest::default())).expect("one");
    let mut wrong = Refs::default();
    let object = refs.take(Some(0)).expect("an object");
    wrong.give_back(object).expect("an object");
    let (_other, other) = parser(&line(), |_, _, _| Ok(pb::ParseReply::default()));
    block_on(other.start::<Parse>((parse(0), wrong))).expect_err("another connection's");
    drop((remote, connection, own));
    assert_eq!(objects.held(), 0);
}
