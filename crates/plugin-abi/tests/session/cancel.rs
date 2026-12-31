//! The caller asks a started op to stop. It keeps polling, and gets the result that the op itself
//! ends with.

use super::ops::artifact;
use super::ops::artifact::op::Read;
use super::ops::executor::op::NoteDep;
use super::pb;
use super::session::cancel::Reason;
use super::session::{Bytes, Cx, Remote};
use super::setup::{Nothing, block_on, connect, line};
use plugin_abi::link::{self, Connection};
use plugin_abi::op::{Arrived as _, Op, Remote as _, Starts as _};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

/// A connection to a root that answers `artifact.read` with `serve`.
fn reader<F>(serve: impl Fn(Cx) -> F + Send + Sync + 'static) -> (Connection, artifact::Handle)
where
    F: Future<Output = anyhow::Result<Bytes>> + Send + 'static,
{
    let root =
        line().serve(move |arrived| arrived.start::<Read>(|_, cx, reply| reply.with(serve(cx))));
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let content = artifact::Handle::new(line().root(connection.peer()));
    (connection, content)
}

fn request() -> pb::ReadRequest {
    pb::ReadRequest::default()
}

/// Answers with the reason that it is stopped for.
async fn stops(cx: Cx) -> anyhow::Result<Bytes> {
    let reason = cx.cancelled().await;
    anyhow::ensure!(cx.cancel_reason() == Some(reason), "two reasons");
    anyhow::bail!("stopped for {reason:?}")
}

fn poll<F: Future + Unpin>(future: &mut F, waker: &Waker) -> Poll<F::Output> {
    std::pin::Pin::new(future).poll(&mut Context::from_waker(waker))
}

/// A waker that counts.
#[derive(Default)]
struct Wakes(AtomicUsize);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn a_cancel_brings_its_reason() {
    let (_open, content) = reader(stops);
    for reason in [Reason::Request, Reason::Timeout, Reason::Shutdown] {
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(wakes.clone());
        let mut read = content.read(request());
        assert!(poll(&mut read, &waker).is_pending());
        read.cancel(reason);
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        let Poll::Ready(end) = poll(&mut read, &waker) else {
            panic!("it has stopped");
        };
        let expected = format!("stopped for {reason:?}");
        assert_eq!(end.expect_err("an error").to_string(), expected);
    }
}

/// A reason that this side cannot read or does not know counts as `Request`, and never as an error.
#[test]
fn unreadable_cancel_is_a_plain_one() {
    let (open, _content) = reader(stops);
    let whys: [(&[u8], Reason); 7] = [
        (&[], Reason::Request),
        (&[0xff], Reason::Request),
        // Bytes in the field of the enum.
        (&[0x0a, 1, 2], Reason::Request),
        (&[8, 0], Reason::Request),
        (&[8, 99], Reason::Request),
        (&[8, 1], Reason::Request),
        (&[8, 2], Reason::Timeout),
    ];
    for (why, reason) in whys {
        let id = <Read as Op<super::session::Session>>::ID;
        let mut read = open.peer().start(id, &[], link::Refs::none());
        read.cancel(why);
        let Err(link::Failure::Error(error)) = block_on(read) else {
            panic!("it stops with an error, for {why:?}");
        };
        let read = super::setup::SCHEMA.read_error;
        let error = read(&error.data, &super::setup::without(&[]));
        assert_eq!(error.to_string(), format!("stopped for {reason:?}"));
    }
}

/// An op that finishes its work in spite of the cancel, or is already done, still succeeds.
#[test]
fn a_cancelled_op_may_succeed() {
    let (_open, content) = reader(|cx| async move {
        cx.cancelled().await;
        Ok(b"all of it"[..].into())
    });
    let mut read = content.read(request());
    read.cancel(Reason::Request);
    assert_eq!(block_on(read).expect("a success").as_ref(), b"all of it");

    let (_open, content) = reader(|_| async { Ok(b"at once"[..].into()) });
    let mut read = content.read(request());
    read.cancel(Reason::Shutdown);
    assert_eq!(block_on(read).expect("a success").as_ref(), b"at once");
}

/// The first cancel wakes the handler. When the handler asks for the reason later, it gets the newest
/// one.
#[test]
fn a_second_cancel_replaces_the_reason() {
    let (_open, content) = reader(|cx| async move {
        let first = cx.cancelled().await;
        let mut yielded = false;
        poll_fn(|_| match std::mem::replace(&mut yielded, true) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        })
        .await;
        anyhow::bail!("{first:?}, then {:?}", cx.cancel_reason())
    });
    let mut read = content.read(request());
    read.cancel(Reason::Request);
    assert!(poll(&mut read, Waker::noop()).is_pending());
    read.cancel(Reason::Timeout);
    let error = block_on(read).expect_err("an error");
    assert_eq!(error.to_string(), "Request, then Some(Timeout)");
}

#[test]
fn a_cancel_after_the_end_is_nothing() {
    let (open, content) = reader(|_| async { Ok(b"done"[..].into()) });
    let mut read = content.read(request());
    let Poll::Ready(end) = poll(&mut read, Waker::noop()) else {
        panic!("it is done at once");
    };
    assert_eq!(end.expect("a success").as_ref(), b"done");
    read.cancel(Reason::Request);
    read.cancel(Reason::Request);
    drop(read);

    // An op that never left this side, because its payload is too long.
    let mut refused = content.write(&vec![0; plugin_abi::limits::RAW_MAX_BYTES + 1]);
    refused.cancel(Reason::Request);
    block_on(refused).expect_err("it says why");

    open.close();
    let mut late = content.read(request());
    late.cancel(Reason::Request);
    block_on(late).expect_err("the connection is closed");
}

/// When the caller drops an op, the handler's future is dropped too. A `Cx` that the handler gave away
/// sees no cancel and no reason.
#[test]
fn a_dropped_op_is_not_cancelled() {
    let kept = Arc::new(Mutex::new(None::<Cx>));
    let keep = kept.clone();
    let (_open, content) = reader(move |cx| {
        *keep.lock().expect("unpoisoned") = Some(cx.clone());
        stops(cx)
    });
    let mut read = content.read(request());
    assert!(poll(&mut read, Waker::noop()).is_pending());
    drop(read);
    let cx = kept
        .lock()
        .expect("unpoisoned")
        .take()
        .expect("it is served");
    assert_eq!(cx.cancel_reason(), None);
    let cancelled = pin!(cx.cancelled());
    let polled = cancelled.poll(&mut Context::from_waker(Waker::noop()));
    assert!(polled.is_pending());
}

/// Each op has a signal of its own.
#[test]
fn a_cancel_is_for_one_op() {
    let (_open, content) = reader(stops);
    let (mut one, mut other) = (content.read(request()), content.read(request()));
    assert!(poll(&mut other, Waker::noop()).is_pending());
    one.cancel(Reason::Request);
    block_on(one).expect_err("it has stopped");
    assert!(poll(&mut other, Waker::noop()).is_pending());
}

/// A call is answered before it returns, so nobody can cancel it.
#[test]
fn a_call_is_never_cancelled() {
    let root = line().serve(|arrived| {
        arrived.call::<NoteDep>(|_, cx| {
            let cancelled = pin!(cx.cancelled());
            let polled = cancelled.poll(&mut Context::from_waker(Waker::noop()));
            anyhow::ensure!(polled.is_pending() && cx.cancel_reason().is_none());
            Ok(pb::NoteDepReply::default())
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let remote: Remote = line().root(connection.peer());
    let addr = pb::AddrView::default();
    let request = pb::NoteDepRequestView {
        addr: addr.into(),
        ..Default::default()
    };
    remote.call::<NoteDep>(request).expect("a reply");
}

/// Wakes the thread that waits for it.
struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Polls when it is woken, as a runtime does. It holds the lock only for one poll.
fn wait_for<F: Future + Unpin>(future: &Mutex<F>) -> F::Output {
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    loop {
        let polled = poll(&mut *future.lock().expect("unpoisoned"), &waker);
        match polled {
            Poll::Ready(end) => return end,
            Poll::Pending => std::thread::park(),
        }
    }
}

const ROUNDS: usize = if cfg!(miri) { 20 } else { 500 };

/// One thread polls the op while another cancels it. The wake of the cancel is never lost.
#[test]
fn a_cancel_from_another_thread_than_the_poll() {
    let (_open, content) = reader(stops);
    for _ in 0..ROUNDS {
        let read = Mutex::new(content.read(request()));
        let end = std::thread::scope(|scope| {
            let end = scope.spawn(|| wait_for(&read));
            read.lock().expect("unpoisoned").cancel(Reason::Timeout);
            end.join().expect("no panic")
        });
        let error = end.expect_err("an error");
        assert_eq!(error.to_string(), "stopped for Timeout");
    }
}

/// What a thread of the handler gives to the future that is polled for the caller.
#[derive(Default)]
struct Slot(Mutex<(Option<Reason>, Option<Waker>)>);

impl Slot {
    fn put(&self, reason: Reason) {
        let mut slot = self.0.lock().expect("unpoisoned");
        slot.0 = Some(reason);
        let waker = slot.1.take();
        drop(slot);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    async fn taken(&self) -> Reason {
        poll_fn(|cx| {
            let mut slot = self.0.lock().expect("unpoisoned");
            slot.1 = Some(cx.waker().clone());
            slot.0.take().map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
}

/// The handler waits for the cancel on a thread of its own, as a handler with a runtime does. So the
/// cancel can arrive in the middle of a poll.
#[test]
fn a_cancel_while_the_handler_is_polled() {
    let (_open, content) = reader(|cx| {
        let slot = Arc::new(Slot::default());
        let put = slot.clone();
        let waits = std::thread::spawn(move || put.put(wait_for(&Mutex::new(cx.cancelled()))));
        async move {
            let reason = slot.taken().await;
            waits.join().expect("no panic");
            anyhow::bail!("stopped for {reason:?}")
        }
    });
    for _ in 0..ROUNDS {
        let mut read = content.read(request());
        read.cancel(Reason::Shutdown);
        let error = wait_for(&Mutex::new(read)).expect_err("an error");
        assert_eq!(error.to_string(), "stopped for Shutdown");
    }
}
