//! What is read where it lies, between protocol numbers: a view is converted like an owned message,
//! and at the newest number it stays in the bytes that came. The laws of the converters themselves
//! are in `numbers.rs`.

use super::calling::{Deps, block_on};
use super::crossing::allocations;
use super::forms::forms;
use super::numbers::at;
use super::ops::executor::{self, op::Result as Results};
use super::references::{Objects, read_reply, read_request, write_reply};
use super::session::{Bytes, Refs, Remote, Session};
use super::{features, pb, wire};
use buffa::{Message as _, MessageView as _};
use plugin_abi::op::{Buffer, Encoded, Op, Request, Terms, Viewed, WithRefs};
use plugin_abi::positions::Refs as _;
use std::sync::Arc;

/// A server's answer with what it got itself.
fn answer(result: &pb::ResultReplyOwnedView, terms: &Terms) -> Encoded<pb::ResultReply> {
    Encoded::of(result.view().clone(), terms).expect("it is good")
}

/// What was converted lies in the room. From 12 on nothing changes this request, so it stays in the
/// bytes that came. What it says is in `chain.rs`.
#[test]
fn only_a_converted_view_lies_in_the_room() {
    for number in 1..=features::NEWEST {
        for old in forms::<wire::ResultRequest>(number) {
            let (bytes, mut room) = (old.encode_to_vec(), Vec::new());
            let read = read_request::<Results>(&bytes, &mut room, Refs::default(), &at(number));
            let read = read.expect("it is read").to_owned_message();
            let converted = (number < 12).then(|| read.expect("a message").encode_to_vec());
            assert_eq!(room, converted.unwrap_or_default(), "from {number}");
        }
    }
}

/// Of the references of a viewed reply, each stays with its artifact.
#[test]
fn a_reference_follows_its_view() {
    let objects = Objects::default();
    let mut refs = objects.refs(2);
    let [first, second] = [0, 1].map(|at| refs.take(Some(at)).expect("two"));
    let artifact = |content| wire::Artifact {
        content: Some(content),
        path: Some("/p".into()),
        ..Default::default()
    };
    let old = wire::ResultReply {
        artifacts: vec![artifact(1), artifact(0)],
        ..Default::default()
    };
    let refs = [first.clone(), second.clone()].into_iter().collect();
    let read = read_reply::<Results>(old.encode_to_vec(), refs, &at(11));
    let (reply, refs) = read.expect("it is read");
    let sent = write_reply::<Results>((answer(&reply, &at(11)), refs), &at(11));
    let (bytes, mut refs) = sent.expect("it is sent");
    let sent = wire::ResultReply::decode_from_slice(&bytes).expect("a message");
    let contents = sent.artifacts.iter().map(|a| a.content);
    assert_eq!(contents.collect::<Vec<_>>(), [Some(0), Some(1)]);
    refs.take(Some(0)).expect("two").send_unknown(1);
    assert_eq!((first.crossed(), second.crossed()), (0, 1));
}

/// A server and a caller of the newest number, with an older one between them.
#[test]
fn a_view_crosses_at_an_older_number() {
    for number in [4, 11, features::NEWEST] {
        let deps = Arc::new(Deps::default());
        let remote = Remote::at(number, at(number).features, move |arrived| {
            executor::route(&deps, arrived)
        });
        let addr = pb::AddrView {
            name: Some("lib"),
            ..Default::default()
        };
        let request = pb::ResultRequestView {
            addr: addr.into(),
            outputs: vec!["out"].into(),
            ..Default::default()
        };
        let reply = block_on(executor::Handle::new(remote).result(request));
        let (reply, refs) = reply.expect("a reply");
        let artifact = reply.artifacts().first().expect("one");
        assert_eq!(artifact.name, Some("lib"), "at {number}");
        assert_eq!(artifact.file.path, Some("/a/path"), "at {number}");
        assert_eq!((artifact.content, refs.len()), (Some(0), 1));
    }
}

/// `executor.result` with no way to an older number.
enum Unchanged {}

impl Op<Session> for Unchanged {
    const ID: u32 = 10;
    const NAME: &'static str = "executor.result";
    type Request = Viewed<pb::ResultRequest>;
    type Reply = WithRefs<Viewed<pb::ResultReply>>;
}

/// At the newest number a view stays in the bytes that came, and having converters costs nothing.
#[test]
fn a_view_of_the_newest_number_stays_in_place() {
    let (objects, terms) = (Objects::default(), at(features::NEWEST));
    let request = pb::ResultRequest {
        outputs: vec!["output".into()],
        ..Default::default()
    };
    let bytes = request.encode_to_vec();
    let mut room = Vec::new();
    let read = || read_request::<Unchanged>(&bytes, &mut room, Refs::default(), &terms).map(drop);
    let (plain, _) = allocations(read);
    let mut room = Vec::new();
    let (count, read) =
        allocations(|| read_request::<Results>(&bytes, &mut room, Refs::default(), &terms));
    let read = read.expect("it is read");
    let output = read.outputs.first().expect("one");
    assert!(bytes.as_ptr_range().contains(&output.as_ptr()));
    assert_eq!(count, plain);

    let mut buffer = Buffer::default();
    let mut write = |view: pb::ResultRequestView<'_>| {
        let (count, sent) = allocations(|| {
            let sent = <<Results as Op<Session>>::Request as Request<Session>>::write(
                view,
                &terms,
                &mut buffer,
            );
            sent.map(|(data, _)| data.len())
        });
        assert_eq!(sent.expect("it is sent"), bytes.len());
        count
    };
    // The first one makes the buffer.
    write(read.clone());
    assert_eq!(write(read), 0);
    assert_eq!(room.capacity(), 0);

    let artifact = pb::Artifact::default().with_name("lib").with_content(0);
    let reply = pb::ResultReply {
        artifacts: vec![artifact],
        ..Default::default()
    };
    let bytes = Bytes::from(reply.encode_to_vec());
    let (shared, refs) = (bytes.clone(), objects.refs(1));
    let (plain, _) = allocations(|| read_reply::<Unchanged>(shared, refs, &terms).map(drop));
    let (shared, refs) = (bytes.clone(), objects.refs(1));
    let (count, read) = allocations(|| read_reply::<Results>(shared, refs, &terms));
    let (read, refs) = read.expect("it is read");
    let name = read.artifacts().first().and_then(|a| a.name);
    let name = name.expect("a name");
    assert!(bytes.as_ptr_range().contains(&name.as_ptr()));
    assert_eq!(count, plain);
    let reply = answer(&read, &terms);
    let (count, sent) = allocations(|| write_reply::<Results>((reply, refs), &terms));
    assert_eq!(*sent.expect("it is sent").0, *bytes);
    let reply = answer(&read, &terms);
    let refs = objects.refs(1);
    let (plain, _) = allocations(|| write_reply::<Unchanged>((reply, refs), &terms).map(drop));
    assert_eq!(count, plain);
}
