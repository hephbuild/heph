//! Ops of each kind, there and back.

use super::ops::artifact::op::Read;
use super::ops::executor::op::NoteDep;
use super::ops::{artifact, executor};
use super::pb;
use super::setup::{Nothing, allocations, block_on, connect, line};
use plugin_abi::op::{Arrived as _, Starts as _};
use std::future::{Future as _, poll_fn};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

fn dep(name: &str) -> pb::NoteDepRequestView<'_> {
    let addr = pb::AddrView {
        name: Some(name),
        ..Default::default()
    };
    pb::NoteDepRequestView {
        addr: addr.into(),
        ..Default::default()
    }
}

#[test]
fn a_call_goes_there_and_back() {
    let root = line().serve(|arrived| {
        arrived.call::<NoteDep>(|request, _| {
            anyhow::ensure!(request.addr.name == Some("dep"), "another address");
            Ok(pb::NoteDepReply::default())
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let deps = executor::Handle::new(line().root(connection.peer()));
    deps.note_dep(dep("dep")).expect("a reply");
    let error = deps.note_dep(dep("bin")).expect_err("an error");
    assert_eq!(error.to_string(), "another address");
}

/// The two allocations are buffa's box for the address, one on each side. The session itself
/// allocates nothing: no buffer, no counter, no list.
#[test]
fn a_call_allocates_only_its_message() {
    let root =
        line().serve(|arrived| arrived.call::<NoteDep>(|_, _| Ok(pb::NoteDepReply::default())));
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let deps = executor::Handle::new(line().root(connection.peer()));
    // The first call makes the buffer, so it is not counted.
    deps.note_dep(dep("dep")).expect("a reply");
    let (count, reply) = allocations(|| deps.note_dep(dep("dep")));
    reply.expect("a reply");
    assert_eq!(count, 2);
}

/// The handler begins before the caller polls. Nobody waits for that first poll, but no wake-up is
/// lost: the caller's waker is woken when the handler can go on.
#[test]
fn a_started_op_begins_at_once() {
    // The waker of each poll that had no answer yet.
    let polls = Arc::new(Mutex::new(Vec::<Waker>::new()));
    let open = Arc::new(AtomicBool::new(false));
    let (polled, opened) = (polls.clone(), open.clone());
    let root = line().serve(move |arrived| {
        let (polled, opened) = (polled.clone(), opened.clone());
        arrived.start::<Read>(|_, _, reply| {
            reply.with(poll_fn(move |cx| {
                if opened.load(Ordering::SeqCst) {
                    return Poll::Ready(Ok(b"content"[..].into()));
                }
                polled.lock().expect("the polls").push(cx.waker().clone());
                Poll::Pending
            }))
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let content = artifact::Handle::new(line().root(connection.peer()));
    let mut read = pin!(content.read(pb::ReadRequest::default()));
    assert_eq!(polls.lock().expect("the polls").len(), 1, "it has begun");

    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(read.as_mut().poll(&mut cx).is_pending());
    open.store(true, Ordering::SeqCst);
    let last = polls.lock().expect("the polls").pop().expect("a poll");
    last.wake();
    assert!(woken.0.load(Ordering::SeqCst), "the caller is woken");
    let Poll::Ready(bytes) = read.as_mut().poll(&mut cx) else {
        panic!("still pending");
    };
    assert_eq!(&bytes.expect("its bytes")[..], b"content");
}

/// A waker that records whether it was woken.
#[derive(Default)]
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// When the handler answers at once, its future is dropped before the caller gets the op, whatever the
/// caller does with the op.
#[test]
fn an_op_that_is_done_at_once_keeps_nothing() {
    let held = Arc::new(());
    let holds = held.clone();
    let root = line().serve(move |arrived| {
        let holds = holds.clone();
        arrived.start::<Read>(|_, _, reply| {
            reply.with(async move {
                let _held = holds;
                Ok(b"content"[..].into())
            })
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let content = artifact::Handle::new(line().root(connection.peer()));
    let read = content.read(pb::ReadRequest::default());
    assert_eq!(Arc::strong_count(&held), 2, "this test's and the root's");
    assert_eq!(&block_on(read).expect("its bytes")[..], b"content");
}

/// The link makes all four allocations of a started op: the served future, the future that crosses,
/// the owner of a reply that is not empty, and the signal for a cancel by the caller. A raw payload
/// is not copied.
#[test]
fn a_start_allocates_four_times() {
    static CONTENT: [u8; 4096] = [7; 4096];
    let root = line().serve(|arrived| {
        arrived.start::<Read>(|_, _, reply| reply.with(async { Ok(CONTENT[..].into()) }))
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let content = artifact::Handle::new(line().root(connection.peer()));
    let read = || block_on(content.read(pb::ReadRequest::default()));
    read().expect("its bytes");
    let (count, bytes) = allocations(read);
    assert_eq!(bytes.expect("its bytes").as_ptr(), CONTENT.as_ptr());
    assert_eq!(count, 4);
}
