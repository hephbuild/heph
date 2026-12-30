//! Ops that a number retired: an older peer still calls them, and has none of the newer ones.

use super::calling::{Deps, Host, block_on};
use super::numbers::at;
use super::ops::{artifact, executor, heph, hook};
use super::references::{Objects, read_request, write_request};
use super::session::{Answer, Arrived, Cx, Refs, Remote};
use super::{features, pb, wire};
use anyhow::ensure;
use buffa::Message;
use plugin_abi::op::Arrived as _;
use plugin_abi::positions::Refs as _;
use std::sync::{Arc, Mutex};

type Noted<T> = Arc<Mutex<Vec<T>>>;

/// Notes the targets that it is told of, and gives back the error.
#[derive(Default)]
struct Told(Noted<String>);

impl hook::Hook for Told {
    type Abilities = ();

    async fn settled(
        &self,
        request: pb::SettledRequest,
        _: Cx,
    ) -> anyhow::Result<pb::SettledReply> {
        let mut told = self.0.lock().expect("the lock");
        told.extend(request.targets);
        Ok(pb::SettledReply {
            notes: request.error.into_iter().collect(),
            ..Default::default()
        })
    }
}

/// An object on a connection of this number, which notes the ids that arrive.
fn noting(
    number: u32,
    route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
) -> (Remote, Noted<u32>) {
    let ids = Noted::default();
    let (features, seen) = (at(number).features, ids.clone());
    let remote = Remote::at(number, features, move |arrived| {
        seen.lock().expect("the lock").push(arrived.op());
        route(arrived)
    });
    (remote, ids)
}

fn hook_at(number: u32) -> (Remote, Noted<String>, Noted<u32>) {
    let told = Told::default();
    let targets = told.0.clone();
    let served = hook::Entry::new("told", told).serve(&at(number).features);
    let (remote, ids) = noting(number, served.route);
    (remote, targets, ids)
}

/// `hook.finished`, `hook.ended` and `hook.settled`, whichever this number has.
fn id_at(number: u32) -> u32 {
    match number {
        ..12 => 15,
        12..14 => 17,
        _ => 23,
    }
}

fn settled(targets: &[&str], error: Option<&str>) -> pb::SettledRequest {
    pb::SettledRequest {
        targets: targets.iter().map(|&target| target.into()).collect(),
        error: error.map(Into::into),
        ..Default::default()
    }
}

/// A caller of the newest number and a server of it, with an older one between them: what crosses
/// is the op that this number has, under its id. Of a chain, every step is taken.
#[test]
fn an_op_crosses_as_the_one_of_its_number() {
    for number in 1..=features::NEWEST {
        for error in [None, Some("no")].into_iter().take_while(|error| {
            // Number 12 is the first that can say why.
            error.is_none() || number >= 12
        }) {
            let (remote, targets, ids) = hook_at(number);
            let request = settled(&["//a:b"], error);
            let reply = block_on(hook::Handle::new(remote).settled(request));
            let notes = reply.expect("it is told").notes;
            assert_eq!(notes, error.as_slice(), "at {number}");
            assert_eq!(*targets.lock().expect("the lock"), ["//a:b"]);
            let id = id_at(number);
            assert_eq!(*ids.lock().expect("the lock"), [id], "at {number}");
        }
    }
}

/// What an older number cannot say is refused by the converter of the number that brought it,
/// however far down the peer is. Nothing crosses.
#[test]
fn a_chain_is_refused_where_it_breaks() {
    for (request, brought, says) in [
        (
            settled(&["//a:b", "//a:c"], None),
            14,
            "SettledRequest cannot be said: more than one target",
        ),
        (
            settled(&["//a:b"], Some("no")),
            12,
            "EndedRequest cannot be said: why a target failed",
        ),
    ] {
        for number in 1..=features::NEWEST {
            let (remote, targets, ids) = hook_at(number);
            let told = block_on(hook::Handle::new(remote).settled(request.clone()));
            if number >= brought {
                told.expect("it is told");
                assert_eq!(*targets.lock().expect("the lock"), request.targets);
                continue;
            }
            let error = told.expect_err("the number cannot say it");
            let before = brought - 1;
            let says = format!("hook.settled: from protocol {brought} to {before}: {says}");
            assert_eq!(error.to_string(), says, "at {number}");
            assert!(ids.lock().expect("the lock").is_empty());
        }
    }
}

/// Number 12 changes a message that `hook.finished` holds, and retires the op as well: both happen,
/// and in the one order that fits. The converter of the pair finds it as 12 has it, both ways.
#[test]
fn a_pair_holds_a_message_that_changes() {
    let (none, pty) = (wire::TERMINAL_KIND_NONE, wire::TERMINAL_KIND_PTY);
    for (is_pty, kind) in [
        (None, None),
        (Some(false), Some(none)),
        (Some(true), Some(pty)),
    ] {
        for number in 1..=features::NEWEST {
            let terminal = pb::Terminal {
                pty: is_pty,
                ..Default::default()
            };
            let request = pb::SettledRequest {
                terminal: terminal.into(),
                ..settled(&["//a:b"], None)
            };
            let sent = write_request::<hook::op::Settled>(request.clone(), &at(number));
            let (bytes, _) = sent.expect("it is sent");
            let sent = match number {
                ..12 => {
                    let sent = wire::FinishedRequest::decode_from_slice(&bytes);
                    let sent = sent.expect("a message");
                    assert_eq!(sent.addr.as_deref(), Some("//a:b"));
                    sent.terminal
                }
                12..14 => {
                    let sent = wire::EndedRequest::decode_from_slice(&bytes);
                    sent.expect("a message").terminal
                }
                _ => {
                    let sent = wire::SettledRequest::decode_from_slice(&bytes);
                    sent.expect("a message").terminal
                }
            };
            let of_number = if number < 12 {
                (kind, None)
            } else {
                (None, is_pty)
            };
            assert!(sent.is_set());
            assert_eq!((sent.kind, sent.pty), of_number, "to {number}");
            let refs = Refs::default();
            let read = read_request::<hook::op::Settled>(&bytes, &mut (), refs, &at(number));
            assert_eq!(read.expect("it is read"), request, "from {number}");
        }
    }
}

/// A pair that is read where it lies, and whose reply names references: each stays with its
/// artifact, which number 12 changes as well.
#[test]
fn a_viewed_pair_crosses_with_its_references() {
    let addrs = ["a", "b"].map(|name| pb::AddrView {
        name: Some(name),
        ..Default::default()
    });
    for number in 1..=features::NEWEST {
        for count in 0..=addrs.len() {
            let deps = Arc::new(Deps::default());
            let (remote, ids) = noting(number, move |arrived| executor::route(&deps, arrived));
            let addrs: Vec<_> = addrs.iter().take(count).cloned().collect();
            let names: Vec<_> = addrs.iter().map(|addr| addr.name).collect();
            let request = pb::FilesRequestView {
                addrs: addrs.into(),
                ..Default::default()
            };
            let reply = executor::Handle::new(remote).files(request);
            if number < 12 && count > 1 {
                assert_eq!(
                    reply.map(drop).expect_err("one at a time").to_string(),
                    "executor.files: from protocol 12 to 11: \
                     FilesRequest cannot be said: more than one target"
                );
                assert!(ids.lock().expect("the lock").is_empty());
                continue;
            }
            let (reply, mut refs) = reply.expect("a reply");
            let id = if number < 12 { 24 } else { 25 };
            assert_eq!(*ids.lock().expect("the lock"), [id], "at {number}");
            let artifacts = reply.artifacts().iter();
            let found: Vec<_> = artifacts.clone().map(|artifact| artifact.name).collect();
            assert_eq!((found, refs.len()), (names, count), "at {number}");
            for artifact in artifacts {
                assert_eq!(artifact.file.path, Some("/a/path"), "at {number}");
                let content = refs.take(artifact.content).expect("its content");
                let read = artifact::Handle::new(content).read(pb::ReadRequest::default());
                assert_eq!(block_on(read).expect("its bytes"), "the output");
            }
        }
    }
}

/// An op of another number is as unknown as one that never was.
#[test]
fn an_op_of_another_number_is_unknown() {
    for number in 1..=features::NEWEST {
        for id in [15, 17, 23] {
            let (remote, ..) = hook_at(number);
            let has = id == id_at(number);
            let is_unknown = match remote.send_unknown(id) {
                Answer::Now(answer) => {
                    let error = answer.map(drop).expect_err("it could only fail");
                    assert_eq!(error.to_string(), format!("no such op: {id}"));
                    true
                }
                Answer::Later(_) => false,
            };
            assert_eq!(is_unknown, !has, "{id} at {number}");
        }
    }
}

/// The one that serves the op `id`, at the newest number and on a connection of this one: what a
/// call as that number wrote it gets, and that no reference is left of it.
fn called(number: u32, id: u32, request: &impl Message) -> anyhow::Result<Vec<u8>> {
    let (host, deps) = <(Arc<Host>, Arc<Deps>)>::default();
    let remote = Remote::at(number, at(number).features, move |arrived| {
        if [21, 22].contains(&id) {
            executor::route(&deps, arrived)
        } else {
            heph::route(&host, arrived)
        }
    });
    let objects = Objects::default();
    let refs = objects.refs(usize::from([18, 21, 22].contains(&id)));
    let answer = remote.cross(id, &request.encode_to_vec(), refs);
    ensure!(objects.held() == 0, "a reference is left");
    let answer = match answer {
        Answer::Now(answer) => answer,
        Answer::Later(answer) => block_on(answer),
    };
    let (bytes, refs) = answer?;
    ensure!(refs.is_empty(), "a reply with references");
    Ok(bytes.to_vec())
}

fn palette_of(kind: Option<i32>) -> wire::PaletteRequest {
    let terminal = wire::Terminal {
        kind,
        ..Default::default()
    };
    wire::PaletteRequest {
        terminal: terminal.into(),
        sample: Some(0),
        ..Default::default()
    }
}

/// An op that a number took away: its converter answers whoever still calls it, in messages of the
/// caller's number and with the features of the connection. It is unknown to everybody else.
#[test]
fn a_removed_op_is_answered() {
    let (none, pty) = (wire::TERMINAL_KIND_NONE, wire::TERMINAL_KIND_PTY);
    let (red, blue) = (wire::COLOUR_RED, wire::COLOUR_BLUE);
    for number in 1..12 {
        for (kind, colours) in [(pty, vec![red, blue]), (none, vec![])] {
            let bytes = called(number, 18, &palette_of(Some(kind))).expect("an answer");
            let reply = wire::PaletteReply::decode_from_slice(&bytes).expect("a reply");
            let has_blue = number >= features::COLOUR_BLUE.since;
            let known = colours.into_iter().filter(|c| has_blue || *c != blue);
            assert_eq!(reply.colours, known.collect::<Vec<_>>(), "at {number}");
            assert_eq!(
                (reply.terminal.kind, reply.terminal.pty),
                (Some(kind), None)
            );
        }
        let beeped = called(number, 19, &wire::BeepRequest::default());
        assert!(beeped.expect("it is taken").is_empty());
    }
    // One that is started.
    for number in 1..13 {
        let bytes = called(number, 20, &wire::BannerRequest::default()).expect("an answer");
        let reply = wire::BannerReply::decode_from_slice(&bytes).expect("a reply");
        assert_eq!(reply.text.as_deref(), Some(""), "at {number}");
    }
    for (number, id) in [(12, 18), (12, 19), (13, 20)] {
        let error = called(number, id, &wire::BeepRequest::default());
        let error = error.expect_err("the number has no such op").to_string();
        assert_eq!(error, format!("no such op: {id}"));
    }
}

fn hint(target: &str) -> wire::HintRequest {
    wire::HintRequest {
        target: Some(target.into()),
        sample: Some(0),
        ..Default::default()
    }
}

fn advice(targets: &[&str]) -> wire::AdviseRequest {
    wire::AdviseRequest {
        targets: targets.iter().map(|&target| target.into()).collect(),
        sample: Some(0),
        ..Default::default()
    }
}

/// An op that had taken over from another one before it was taken away itself: whoever has either
/// of them is answered in its own messages, and the one converter that answers is for the last.
#[test]
fn a_removed_op_answers_for_those_before_it() {
    for number in 1..14 {
        let bytes = called(number, 21, &hint("//a:b")).expect("an answer");
        let reply = wire::HintReply::decode_from_slice(&bytes).expect("a reply");
        assert_eq!(reply.taken, Some(true), "at {number}");
    }
    let bytes = called(14, 22, &advice(&["//a:b", "//a:c"])).expect("an answer");
    let reply = wire::AdviseReply::decode_from_slice(&bytes).expect("a reply");
    assert_eq!(reply.taken, Some(2));
    for (number, id) in [(13, 22), (14, 21), (15, 21), (15, 22)] {
        let error = called(number, id, &hint("//a:b"));
        let error = error.expect_err("the number has no such op").to_string();
        assert_eq!(error, format!("no such op: {id}"), "at {number}");
    }
}
