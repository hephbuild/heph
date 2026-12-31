//! The limits on what a message may hold: at each limit and one above it, on the side that sends and
//! on the side that receives. The numbers themselves are in `protocol/limits.txt`.

use super::ops::artifact::op::{Read, Write};
use super::ops::driver::op::Parse;
use super::ops::executor::op::NoteDep;
use super::ops::heph::op::{Asset, Log};
use super::ops::plugin::op::Create;
use super::ops::{artifact, executor, heph};
use super::pb;
use super::session::{Answer, Arrived, Limits, Line, Refs, Remote};
use super::setup::{Nothing, Objects, block_on, connect, line, line_with};
use pb::viewed::__buffa::view::oneof::sealed::Kind;
use plugin_abi::limits::{MESSAGE_MAX_DEPTH, RAW_MAX_BYTES};
use plugin_abi::link::Connection;
use plugin_abi::op::{Arrived as _, Remote as _, Starts as _};
use std::sync::{Arc, Mutex};

/// How much each op below sends of the thing that its limit is about.
const AMOUNT: usize = 64;

/// The other side's root, which serves `route`.
fn root(
    caller: &Line,
    serving: &Line,
    route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
) -> (Connection, Remote) {
    let connection = connect(serving.serve(route).into_object(), Arc::new(Nothing));
    let remote = caller.root(connection.peer());
    (connection, remote)
}

/// Runs `op` with a limit of exactly what it sends on both sides, and then with one less on each side
/// in turn. `op` gets the caller's line and then the server's. Its error must begin with `by_caller`
/// or `by_server`, depending on which side has the lower limit.
fn held_by_both_sides(
    limits: fn(usize) -> Limits,
    op: fn(&Line, &Line) -> anyhow::Result<()>,
    [by_caller, by_server]: [&str; 2],
) {
    let at = || line_with(&[], &limits(AMOUNT));
    let below = || line_with(&[], &limits(AMOUNT - 1));
    op(&at(), &at()).expect("at the limit");
    for (caller, server, expected) in [(below(), at(), by_caller), (at(), below(), by_server)] {
        let error = op(&caller, &server).expect_err("one too many");
        assert!(format!("{error:#}").starts_with(expected), "{error:#}");
    }
}

#[test]
fn limits_of_the_bytes_of_a_message() {
    fn request(caller: &Line, server: &Line) -> anyhow::Result<()> {
        // The other 4 bytes are two tags and two lengths.
        let name = "x".repeat(AMOUNT - 4);
        let addr = pb::AddrView {
            name: Some(&name),
            ..Default::default()
        };
        let request = pb::NoteDepRequestView {
            addr: addr.into(),
            ..Default::default()
        };
        let (_open, remote) = root(caller, server, |arrived| {
            arrived.call::<NoteDep>(|_, _| Ok(pb::NoteDepReply::default()))
        });
        executor::Handle::new(remote).note_dep(request).map(drop)
    }
    fn reply(caller: &Line, server: &Line) -> anyhow::Result<()> {
        let (_open, remote) = root(caller, server, |arrived| {
            arrived.start::<Asset>(|_, _, reply| {
                let answer = pb::AssetReply::default().with_path("x".repeat(AMOUNT - 2));
                reply.with(async { Ok(answer) })
            })
        });
        block_on(remote.start::<Asset>(pb::AssetRequest::default())).map(drop)
    }
    let limits = |message| Limits {
        message,
        ..Limits::default()
    };
    let sides = [
        "sending executor.note_dep: ",
        "the request of executor.note_dep: ",
    ];
    held_by_both_sides(limits, request, sides);
    held_by_both_sides(limits, reply, ["the reply of heph.asset: "; 2]);
}

#[test]
fn limits_of_a_raw_payload() {
    fn request(caller: &Line, server: &Line) -> anyhow::Result<()> {
        let (_open, remote) = root(caller, server, |arrived| {
            arrived
                .start::<Write>(|_, _, reply| reply.with(async { Ok(pb::WriteReply::default()) }))
        });
        block_on(artifact::Handle::new(remote).write(&[7; AMOUNT])).map(drop)
    }
    fn reply(caller: &Line, server: &Line) -> anyhow::Result<()> {
        let (_open, remote) = root(caller, server, |arrived| {
            arrived.start::<Read>(|_, _, reply| reply.with(async { Ok(vec![7; AMOUNT].into()) }))
        });
        block_on(artifact::Handle::new(remote).read(pb::ReadRequest::default())).map(drop)
    }
    let limits = |raw| Limits {
        raw,
        ..Limits::default()
    };
    let sides = [
        "sending artifact.write: ",
        "the request of artifact.write: ",
    ];
    held_by_both_sides(limits, request, sides);
    held_by_both_sides(limits, reply, ["the reply of artifact.read: "; 2]);
}

/// Every request of the toy names at most one object, so for a request the limit is 1 or 0.
#[test]
fn limits_of_the_references_of_a_message() {
    fn request(caller: &Line, server: &Line) -> anyhow::Result<()> {
        let (_open, remote) = root(caller, server, |arrived| {
            arrived
                .start::<Parse>(|_, _, reply| reply.with(async { Ok(pb::ParseReply::default()) }))
        });
        let asker = pb::Asker::default().with_executor(0);
        let request = pb::ParseRequest {
            asker: asker.into(),
            ..Default::default()
        };
        let refs = Objects::default().refs(caller, 1);
        block_on(remote.start::<Parse>((request, refs))).map(drop)
    }
    fn reply(caller: &Line, server: &Line) -> anyhow::Result<()> {
        let (_open, remote) = root(caller, server, |arrived| {
            arrived.start::<Create>(|_, cx, reply| {
                let refs: Refs = Objects::default().refs(cx.line(), AMOUNT);
                let component = |object: usize| pb::Component {
                    object: u32::try_from(object).ok(),
                    kind: Some(pb::HookDecl::default().into()),
                    ..Default::default()
                };
                let created = pb::CreateReply {
                    components: (0..AMOUNT).map(component).collect(),
                    ..Default::default()
                };
                reply.with(async { Ok((created, refs)) })
            })
        });
        block_on(remote.start::<Create>(pb::CreateRequest::default())).map(drop)
    }
    let of_request = |limit: usize| Limits {
        references: limit + 1 - AMOUNT,
        ..Limits::default()
    };
    let of_reply = |references| Limits {
        references,
        ..Limits::default()
    };
    let sides = ["sending driver.parse: ", "the request of driver.parse: "];
    held_by_both_sides(of_request, request, sides);
    held_by_both_sides(of_reply, reply, ["the reply of plugin.create: "; 2]);
}

/// `count` chests, each inside the next one.
fn chests(count: usize) -> pb::CreateRequest {
    let chest = |inner| pb::Chest {
        inner,
        kind: Some(pb::chest::Kind::Open(String::new())),
        ..Default::default()
    };
    let outermost = (1..count).fold(chest(vec![]), |inner, _| chest(vec![inner]));
    pb::CreateRequest {
        chest: outermost.into(),
        ..Default::default()
    }
}

/// A message that is nested too deep fails only its own op, with a text that says why.
#[test]
fn deep_value_is_an_error() {
    let (_open, remote) = root(&line(), &line(), |arrived| {
        arrived.start::<Create>(|_, _, reply| {
            reply.with(async { Ok((pb::CreateReply::default(), Refs::default())) })
        })
    });
    let create = |depth| block_on(remote.start::<Create>(chests(depth)));
    create(MESSAGE_MAX_DEPTH).expect("at the limit");
    let error = create(MESSAGE_MAX_DEPTH + 1).expect_err("one too deep");
    let expected = "the request of plugin.create: reading the request: recursion limit exceeded";
    assert_eq!(format!("{error:#}"), expected);
    create(1).expect("the next one is served");
}

/// Only the reader finds that a one-way op is nested too deep. Nobody waits for an answer, so the
/// reader counts it.
#[test]
fn deep_one_way_is_counted() {
    let receiving = line();
    let (_open, remote) = root(&line(), &receiving, |arrived| {
        arrived.notify::<Log>(|_, _| ())
    });
    let log = heph::Handle::new(remote);
    let send = |depth| {
        let sealed = |inner: Vec<pb::SealedView<'static>>| pb::SealedView {
            inner: inner.into(),
            kind: Some(Kind::Password("")),
            ..Default::default()
        };
        let outermost = (1..depth).fold(sealed(vec![]), |inner, _| sealed(vec![inner]));
        log.log(pb::LogRequestView {
            sealed: outermost.into(),
            ..Default::default()
        })
    };
    send(MESSAGE_MAX_DEPTH).expect("sent");
    assert_eq!(receiving.unserved(), 0);
    send(MESSAGE_MAX_DEPTH + 1).expect("sent");
    assert_eq!(receiving.unserved(), 1);
}

/// The address and the content of each payload that [`writer`]'s root got with `artifact.write`.
type Payloads = Arc<Mutex<Vec<(usize, Vec<u8>)>>>;

fn writer(caller: &Line) -> (Connection, artifact::Handle, Payloads) {
    let payloads = Payloads::default();
    let kept = payloads.clone();
    let (open, remote) = root(caller, &line(), move |arrived| {
        arrived.start::<Write>(|data, _, reply| {
            let mut kept = kept.lock().expect("unpoisoned");
            kept.push((data.as_ptr().addr(), data.to_vec()));
            reply.with(async { Ok(pb::WriteReply::default()) })
        })
    });
    (open, artifact::Handle::new(remote), payloads)
}

/// A raw payload arrives without a copy and is not decoded: these bytes would be a broken message.
#[test]
fn raw_is_passed_through() {
    let (_open, content, payloads) = writer(&line());
    let data = [0xff, 0, 7, 0xff];
    block_on(content.write(&data)).expect("written");
    block_on(content.write(&[])).expect("written");
    let payloads = payloads.lock().expect("unpoisoned");
    let [(at, bytes), (_, empty)] = &payloads[..] else {
        panic!("two payloads: {payloads:?}");
    };
    assert_eq!((*at, &bytes[..]), (data.as_ptr().addr(), &data[..]));
    assert!(empty.is_empty());
}

#[test]
fn raw_sender_splits() {
    // Miri takes minutes for 4 MiB.
    let raw = if cfg!(miri) { 4096 } else { RAW_MAX_BYTES };
    let limits = Limits {
        raw,
        ..Limits::default()
    };
    let caller = line_with(&[], &limits);
    let (open, content, payloads) = writer(&caller);
    let mut data = vec![1; raw + 1];
    data[raw] = 2;
    block_on(content.write(&data)).expect_err("too long for one");
    let terms = caller.root(open.peer());
    for piece in terms.terms().pieces(&data) {
        block_on(content.write(piece)).expect("written");
    }
    let payloads = payloads.lock().expect("unpoisoned");
    let lengths: Vec<_> = payloads.iter().map(|(_, bytes)| bytes.len()).collect();
    assert_eq!(lengths, [raw, 1]);
    assert!(payloads.iter().flat_map(|(_, bytes)| bytes).eq(&data));
}
