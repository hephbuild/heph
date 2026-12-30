//! A message and its references fit each other exactly, or the call fails and every one is ended.

use super::crossing::{allocations, without};
use super::ops::driver::op::Parse;
use super::ops::executor::op::Result as Results;
use super::ops::plugin::op::Create;
use super::ops::{artifact, heph};
use super::session::{Answer, Bytes, Refs, Remote, Room, Session};
use super::{features, pb, wire};
use buffa::Message as _;
use plugin_abi::codec::{Bad, Past as _, What};
use plugin_abi::feature::Features;
use plugin_abi::op::{
    Buffer, Encoded, Op, Remote as _, Reply, ReplyIn, ReplyOut, Request, RequestIn, RequestOut,
    Terms,
};
use plugin_abi::positions::Refs as _;
use std::sync::Arc;

/// Objects, and how many of them are still held by somebody.
#[derive(Default)]
pub struct Objects(Arc<()>);

impl Objects {
    pub fn refs(&self, count: usize) -> Refs {
        let object = |_| {
            let held = self.0.clone();
            Remote::new(without(&[]), move |arrived| {
                let _ = &held;
                plugin_abi::op::Arrived::unknown(arrived)
            })
        };
        (0..count).map(object).collect()
    }

    pub fn held(&self) -> usize {
        Arc::strong_count(&self.0) - 1
    }
}

pub fn terms(features: Features) -> Terms {
    let remote = Remote::new(features, |_| {
        Answer::Now(Err(anyhow::anyhow!("not called")))
    });
    remote.terms().clone()
}

fn component(object: u32) -> pb::Component {
    let mut component = pb::Component::default().with_object(object);
    component.kind = Some(pb::HookDecl::default().into());
    component
}

fn components(objects: &[u32]) -> pb::CreateReply {
    pb::CreateReply {
        components: objects.iter().copied().map(component).collect(),
        ..Default::default()
    }
}

fn artifacts(contents: &[u32]) -> pb::ResultReply {
    let artifact = |content: &u32| pb::Artifact::default().with_content(*content);
    pb::ResultReply {
        artifacts: contents.iter().map(artifact).collect(),
        ..Default::default()
    }
}

fn refusal<T>(result: anyhow::Result<T>) -> What {
    let error = result.err().expect("it has to be refused");
    error.downcast::<Bad>().expect("a `Bad`").what
}

// The four halves of an op, as a session runs them.

pub fn write_request<O: Op<Session>>(
    request: RequestOut<'_, O, Session>,
    terms: &Terms,
) -> anyhow::Result<(Vec<u8>, Refs)> {
    let mut buffer = Buffer::default();
    let written = <O::Request as Request<Session>>::write(request, terms, &mut buffer);
    written.map(|(data, refs)| (data.to_vec(), refs))
}

pub fn read_request<'a, O: Op<Session>>(
    data: &'a [u8],
    room: &'a mut Room<O>,
    refs: Refs,
    terms: &Terms,
) -> anyhow::Result<RequestIn<'a, O, Session>> {
    <O::Request as Request<Session>>::read(data, room, refs, terms)
}

pub fn write_reply<O: Op<Session>>(
    reply: ReplyOut<O, Session>,
    terms: &Terms,
) -> anyhow::Result<(Bytes, Refs)> {
    <O::Reply as Reply<Session>>::write(reply, terms)
}

/// Without its check.
pub fn read_reply<O: Op<Session>>(
    bytes: impl Into<Bytes>,
    refs: Refs,
    terms: &Terms,
) -> anyhow::Result<ReplyIn<O, Session>> {
    <O::Reply as Reply<Session>>::read(bytes.into(), refs, terms)
}

pub fn check_reply<O: Op<Session>>(
    reply: &ReplyIn<O, Session>,
    terms: &Terms,
) -> anyhow::Result<()> {
    <O::Reply as Reply<Session>>::check(reply, terms)
}

/// Every way in which positions and references do not fit, sent and received, owned and viewed.
#[test]
fn a_misfit_fails_and_ends_all() {
    let objects = Objects::default();
    let terms = terms(without(&[]));
    for (named, count, what) in [
        (&[0, 2][..], 2, What::NoReference(2)),
        (&[0, 1], 0, What::NoReference(1)),
        (&[1, 1], 2, What::SharedReference(1)),
        (&[0], 3, What::UnnamedReference(1)),
        (&[], 1, What::UnnamedReference(0)),
    ] {
        let refs = || objects.refs(count);
        let sent = write_reply::<Create>((components(named), refs()), &terms);
        assert_eq!(refusal(sent), what);
        assert_eq!(objects.held(), 0);

        let bytes = components(named).encode_to_vec();
        let reply = read_reply::<Create>(bytes, refs(), &terms).expect("it is only read");
        assert_eq!(refusal(check_reply::<Create>(&reply, &terms)), what);
        assert_eq!(objects.held(), count);
        drop(reply);
        assert_eq!(objects.held(), 0);

        let message = artifacts(named).encode_to_vec();
        let view = <pb::ResultReplyView as buffa::MessageView>::decode_view(&message);
        let encoded = Encoded::of(view.expect("a view"), &terms).expect("no references yet");
        let sent = write_reply::<Results>((encoded, refs()), &terms);
        assert_eq!(refusal(sent), what);
        assert_eq!(objects.held(), 0);

        let reply = read_reply::<Results>(message, refs(), &terms).expect("it is only read");
        assert_eq!(refusal(check_reply::<Results>(&reply, &terms)), what);
        drop(reply);
        assert_eq!(objects.held(), 0);
    }

    for (named, count, what) in [
        (Some(1), 1, What::NoReference(1)),
        (Some(0), 2, What::UnnamedReference(1)),
        (None, 1, What::UnnamedReference(0)),
    ] {
        let request = pb::ParseRequest {
            asker: pb::Asker {
                executor: named,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let bytes = request.encode_to_vec();
        let read = read_request::<Parse>(&bytes, &mut (), objects.refs(count), &terms);
        assert_eq!(refusal(read), what);
        let sent = write_request::<Parse>((request, objects.refs(count)), &terms);
        assert_eq!(refusal(sent), what);
        assert_eq!(objects.held(), 0);
    }
}

/// A payload that cannot name a reference comes with none, whatever it is.
#[test]
fn nothing_comes_beside_a_payload_without_references() {
    fn request<O: Op<Session>>(objects: &Objects, terms: &Terms) {
        let mut room = Room::<O>::default();
        let read = read_request::<O>(&[], &mut room, objects.refs(1), terms);
        assert_eq!(refusal(read), What::UnnamedReference(0), "{}", O::NAME);
        assert_eq!(objects.held(), 0);
    }
    fn reply<O: Op<Session>>(objects: &Objects, terms: &Terms) {
        let read = read_reply::<O>(Vec::new(), objects.refs(1), terms);
        assert_eq!(refusal(read), What::UnnamedReference(0), "{}", O::NAME);
        assert_eq!(objects.held(), 0);
    }
    let (objects, terms) = (Objects::default(), terms(without(&[])));
    request::<heph::op::Asset>(&objects, &terms);
    request::<heph::op::Log>(&objects, &terms);
    request::<artifact::op::Write>(&objects, &terms);
    reply::<heph::op::Asset>(&objects, &terms);
    reply::<heph::op::Log>(&objects, &terms);
    reply::<artifact::op::Read>(&objects, &terms);
}

/// What a fallback leaves out takes its reference along, and the others are numbered anew. Before
/// that the message is held to the rule as its author wrote it.
#[test]
fn a_dropped_field_ends_its_reference() {
    let objects = Objects::default();
    let terms = terms(without(&[&features::DRIVER]));
    let mut message = components(&[2, 0, 1]);
    let first = message.components.first_mut().expect("three");
    first.kind = Some(pb::DriverDecl::default().into());

    let refs = objects.refs(3);
    let sent = write_reply::<Create>((message.clone(), refs), &terms);
    let (bytes, refs) = sent.expect("it is sent");
    let sent = pb::CreateReply::decode_from_slice(&bytes).expect("a message");
    let named: Vec<_> = sent.components.iter().map(|c| c.object).collect();
    assert_eq!(named, [Some(0), Some(1)]);
    assert_eq!((refs.len(), objects.held()), (2, 2));
    let reply = read_reply::<Create>(bytes, refs, &terms).expect("it is read");
    check_reply::<Create>(&reply, &terms).expect("they fit");
    drop(reply);

    let sent = write_reply::<Create>((message, objects.refs(4)), &terms);
    assert_eq!(refusal(sent), What::UnnamedReference(3));
    assert_eq!(objects.held(), 0);
}

/// In the tree of all numbers, retired fields name references, too.
#[test]
fn the_wire_tree_names_its_references() {
    let mut request = wire::ParseRequest {
        executor: Some(2),
        trace: Some(0),
        ..Default::default()
    };
    let mut kept = Vec::new();
    request.renumber(&mut kept);
    assert_eq!(kept, [2, 0]);
    assert_eq!((request.executor, request.trace), (Some(0), Some(1)));
}

#[test]
fn a_fit_costs_nothing() {
    let (objects, terms) = (Objects::default(), terms(without(&[])));
    for named in [&[][..], &[0]] {
        let (bytes, refs) = (artifacts(named).encode_to_vec(), objects.refs(named.len()));
        let reply = read_reply::<Results>(bytes, refs, &terms).expect("it is read");
        let (count, checked) = allocations(|| check_reply::<Results>(&reply, &terms));
        checked.expect("they fit");
        assert_eq!(count, 0);
    }

    let mut buffer = Buffer::default();
    for round in 0..2 {
        let request = pb::ParseRequest {
            asker: pb::Asker::default().with_executor(0).into(),
            ..Default::default()
        };
        let refs = objects.refs(1);
        let (count, sent) = allocations(|| {
            let sent = <<Parse as Op<Session>>::Request as Request<Session>>::write(
                (request, refs),
                &terms,
                &mut buffer,
            );
            sent.map(|(data, refs)| (data.len(), refs))
        });
        assert_eq!(sent.expect("it is sent").1.len(), 1);
        // The first one makes the buffer.
        assert!(round == 0 || count == 0, "{count}");
    }
}
