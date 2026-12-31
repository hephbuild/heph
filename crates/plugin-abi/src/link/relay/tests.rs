//! heph, a host and its guests, all in this process, over the real tables. The host opens a guest the way
//! heph's protocol does: heph's root for the guest comes with the request, and the guest's root goes with
//! the reply.
#![allow(
    clippy::unwrap_in_result,
    reason = "the objects below are test code, though clippy only exempts #[test] functions"
)]

use super::*;
use crate::capi::Entry;
use crate::link::{Answer, Connection, Link, Plugin, PortFns};
use std::collections::HashMap;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{LazyLock, Mutex};
use std::task::{Wake, Waker};
use std::thread;

/// Of the host's root: a guest.
const OPEN: u32 = 1;
/// The payload and the references, as they came.
const ECHO: u32 = 2;
/// The same as an error.
const FAIL: u32 = 3;
/// The name of the side that answers.
const WHO: u32 = 4;
/// The same new object, twice.
const TWICE: u32 = 5;
const KEEP: u32 = 6;
/// What was kept, given back.
const GIVE: u32 = 7;
/// Answers once [`Side::open_gate`] was called.
const GATE: u32 = 8;
/// Writes each cancel down, and stops at `two`.
const STUBBORN: u32 = 9;
const LOG: u32 = 10;
/// Sends the other side's root a [`LOG`], from inside this call.
const LOG_BACK: u32 = 11;
/// Starts a [`GATE`] at the other side's root.
const ASK: u32 = 12;

/// heph, or a guest: what a test and its objects share.
struct Side {
    name: String,
    things: AtomicUsize,
    log: Mutex<Vec<String>>,
    kept: Mutex<Vec<Ref>>,
    gate: Mutex<(bool, Option<Waker>)>,
    /// Gets a message for each future that waits at the gate.
    waits: Sender<()>,
}

impl Side {
    fn new(name: &str) -> (Arc<Self>, Receiver<()>) {
        let (waits, waiting) = channel();
        let side = Self {
            name: name.to_owned(),
            things: AtomicUsize::default(),
            log: Mutex::default(),
            kept: Mutex::default(),
            gate: Mutex::default(),
            waits,
        };
        (Arc::new(side), waiting)
    }

    fn thing(self: &Arc<Self>) -> Arc<Thing> {
        self.things.fetch_add(1, SeqCst);
        Arc::new(Thing(self.clone()))
    }

    fn things(&self) -> usize {
        self.things.load(SeqCst)
    }

    fn note(&self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes).into_owned();
        self.log.lock().unwrap().push(text);
    }

    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    fn open_gate(&self) {
        let waker = {
            let mut gate = self.gate.lock().unwrap();
            gate.0 = true;
            gate.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    async fn at_the_gate(&self) {
        std::future::poll_fn(|cx| {
            let mut gate = self.gate.lock().unwrap();
            if gate.0 {
                return Poll::Ready(());
            }
            gate.1 = Some(cx.waker().clone());
            drop(gate);
            // Fails when the test has dropped the receiver, because it does not wait for this.
            let _nobody = self.waits.send(());
            Poll::Pending
        })
        .await;
    }
}

struct Thing(Arc<Side>);

impl Drop for Thing {
    fn drop(&mut self) {
        self.0.things.fetch_sub(1, SeqCst);
    }
}

impl Object for Thing {
    fn call(&self, op: u32, request: Request<'_>, peer: Peer) -> Outcome {
        let Request { data, refs } = request;
        let side = &self.0;
        Ok(match op {
            ECHO => Message::new(data.to_vec(), refs),
            FAIL => return Err(Refusal::Error(Message::new(data.to_vec(), refs))),
            WHO => side.name.clone().into_bytes().into(),
            TWICE => {
                let thing = side.thing();
                Message::new(vec![], [Ref::Local(thing.clone()), Ref::Local(thing)])
            }
            KEEP => {
                side.kept
                    .lock()
                    .unwrap()
                    .extend(refs.0.into_iter().flatten());
                Message::default()
            }
            GIVE => {
                let kept = std::mem::take(&mut *side.kept.lock().unwrap());
                Message::new(vec![], kept.into_iter().collect::<Refs>())
            }
            LOG => {
                side.note(data);
                Message::default()
            }
            LOG_BACK => {
                peer.notify(LOG, data);
                Message::default()
            }
            _ => return Err(Refusal::NoSuchOp),
        })
    }

    fn start(self: Arc<Self>, op: u32, request: Request<'_>, cx: &Start) -> Started {
        let (peer, cancel) = (cx.peer(), cx.cancel());
        match op {
            GATE => Started::future(async move {
                self.0.at_the_gate().await;
                Ok(self.0.name.clone().into_bytes().into())
            }),
            STUBBORN => {
                let mut heard = None;
                Started::future(std::future::poll_fn(move |_| {
                    let why = cancel.why();
                    if why.as_ref().map(Arc::as_ptr) == heard.as_ref().map(Arc::as_ptr) {
                        return Poll::Pending;
                    }
                    heard = why;
                    let why = heard.as_deref().unwrap_or_default();
                    self.0.note(why);
                    match why {
                        b"two" => Poll::Ready(Err(Refusal::Error(why.to_vec().into()))),
                        _ => Poll::Pending,
                    }
                }))
            }
            ASK => Started::future(async move {
                let answer = peer.start(GATE, &[], Refs::none()).await;
                answer.map_err(|failure| Refusal::Error(failure.to_string().into_bytes().into()))
            }),
            _ => Started::Ready(self.call(op, request, peer)),
        }
    }
}

fn error(text: &str) -> Vec<u8> {
    format!("error: {text}").into()
}

/// The guests that are opened next, by hello: `accept` has nothing else to find one with.
static GUESTS: LazyLock<Mutex<HashMap<Vec<u8>, Arc<Side>>>> = LazyLock::new(Mutex::default);

struct Guest;
impl Plugin for Guest {
    fn accept(hello: &[u8], _: Link, _: PortFns) -> Answer {
        let side = GUESTS.lock().unwrap().remove(hello);
        let root = side.expect("a guest of this test").thing();
        let (hello, root) = (hello.to_vec(), Some(root as _));
        Answer { hello, root }
    }
    fn refuse(why: &str) -> Vec<u8> {
        why.into()
    }
    fn error(text: &str) -> Vec<u8> {
        error(text)
    }
}

/// The host's connections with its guests, by the guests' hellos.
type Open = Arc<Mutex<Option<Connection>>>;
static OPENED: LazyLock<Mutex<HashMap<Vec<u8>, Open>>> = LazyLock::new(Mutex::default);

struct Host;
impl Plugin for Host {
    fn accept(_: &[u8], _: Link, _: PortFns) -> Answer {
        let (hello, root) = (Vec::new(), Some(Arc::new(Self) as _));
        Answer { hello, root }
    }
    fn refuse(why: &str) -> Vec<u8> {
        why.into()
    }
    fn error(text: &str) -> Vec<u8> {
        error(text)
    }
}

impl Object for Host {
    fn start(self: Arc<Self>, op: u32, request: Request<'_>, _: &Start) -> Started {
        assert_eq!(op, OPEN);
        let Request { data, mut refs } = request;
        let heph = Arc::new(refs.take_remote(0).expect("heph's root"));
        let connected = Entry::of::<Guest>().connect(data, pass_on(heph, error), error);
        let connection = connected.expect("a guest").connection;
        let peer = connection.peer();
        let open: Open = Arc::new(Mutex::new(Some(connection)));
        let opened = OPENED.lock().unwrap().insert(data.to_vec(), open.clone());
        assert!(opened.is_none());
        let root = pass_on_to(peer, open, error);
        Started::Ready(Ok(Message::new(vec![], [Ref::Local(root)])))
    }
}

struct Opened {
    /// What heph calls.
    root: Remote,
    side: Arc<Side>,
    waiting: Receiver<()>,
    /// The host's connection with it.
    open: Open,
}

/// The connection with a host, and heph.
fn host() -> (Connection, Arc<Side>, Receiver<()>) {
    let (heph, waiting) = Side::new("heph");
    let connected = Entry::of::<Host>().connect(&[], heph.thing(), error);
    (connected.expect("a host").connection, heph, waiting)
}

fn guest(host: &Connection, heph: &Arc<Side>, name: &str) -> Opened {
    static KEY: AtomicU64 = AtomicU64::new(0);
    let hello = KEY.fetch_add(1, SeqCst).to_le_bytes();
    let (side, waiting) = Side::new(name);
    GUESTS.lock().unwrap().insert(hello.to_vec(), side.clone());
    let refs = Refs::from([Ref::Local(heph.thing())]);
    let reply = block_on(host.peer().start(OPEN, &hello, refs));
    let root = reply
        .expect("a guest")
        .refs
        .take_remote(0)
        .expect("its root");
    let open = OPENED.lock().unwrap().remove(&hello[..]);
    Opened {
        root,
        side,
        waiting,
        open: open.expect("opened"),
    }
}

struct Unpark(thread::Thread);
impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
            return out;
        }
        thread::park();
    }
}

fn poll_once(future: &mut ReplyFuture) -> Poll<Result<Message, Failure>> {
    Pin::new(future).poll(&mut Context::from_waker(Waker::noop()))
}

fn text(answer: Result<Message, Failure>) -> String {
    let message = match answer {
        Ok(message) | Err(Failure::Error(message)) => message,
        Err(other) => panic!("no message: {other:?}"),
    };
    String::from_utf8_lossy(&message.data).into_owned()
}

fn is(back: Option<Ref>, own: &Arc<Thing>) -> bool {
    matches!(back, Some(Ref::Local(back)) if std::ptr::addr_eq(Arc::as_ptr(&back), Arc::as_ptr(own)))
}

/// Through `call` and `start`, as an answer and as an error.
#[test]
fn an_object_comes_back_through_a_relay() {
    let (host, heph, _waiting) = host();
    let guest = guest(&host, &heph, "guest");
    let base = (host.live_objects(), heph.things(), guest.side.things());

    let own = heph.thing();
    let sent = || Refs::from([Ref::Local(own.clone()), Ref::Local(own.clone())]);
    for op in [ECHO, FAIL] {
        for answer in [
            guest.root.call(op, b"\xff\0", sent()),
            block_on(guest.root.start(op, b"\xff\0", sent())),
        ] {
            let mut answer = match (op, answer) {
                (ECHO, Ok(answer)) | (FAIL, Err(Failure::Error(answer))) => answer,
                (_, other) => panic!("{other:?}"),
            };
            assert_eq!(&answer.data[..], b"\xff\0");
            assert!(is(answer.refs.take(0), &own) && is(answer.refs.take(1), &own));
        }
    }
    // The guest keeps two references to it, calls one, and gives both back.
    guest.root.call(KEEP, &[], sent()).expect("kept");
    assert_eq!(host.live_objects(), base.0 + 2);
    let kept = guest.side.kept.lock().unwrap();
    let [Ref::Remote(one), Ref::Remote(_)] = &kept[..] else {
        panic!("{kept:?}")
    };
    assert_eq!(text(one.call(WHO, &[], Refs::none())), "heph");
    drop(kept);
    let mut back = guest
        .root
        .call(GIVE, &[], Refs::none())
        .expect("given")
        .refs;
    assert!(is(back.take(0), &own) && is(back.take(1), &own));
    drop(own);

    // The guest's own: heph holds it twice, and gives one back while an op of it runs.
    let mut twice = guest.root.call(TWICE, &[], Refs::none()).expect("two").refs;
    let [first, second] = [0, 1].map(|at| twice.take_remote(at).expect("an object"));
    let mut running = first.start(GATE, &[], Refs::none());
    assert!(poll_once(&mut running).is_pending());
    guest.waiting.recv().expect("it runs");
    let refs = Refs::from([Ref::Remote(first)]);
    block_on(guest.root.start(KEEP, &[], refs)).expect("kept");
    let kept = guest.side.kept.lock().unwrap().pop();
    let Some(Ref::Local(kept)) = kept else {
        panic!("not the guest's own: {kept:?}")
    };
    let kept: Arc<dyn Any + Send + Sync> = kept;
    assert!(kept.is::<Thing>());
    drop(kept);
    guest.side.open_gate();
    assert_eq!(text(block_on(running)), "guest");
    assert_eq!(text(second.call(WHO, &[], Refs::none())), "guest");
    drop(second);

    let now = (host.live_objects(), heph.things(), guest.side.things());
    assert_eq!(now, base);
    let guests = |open: &Open| open.lock().unwrap().as_ref().map(Connection::live_objects);
    assert_eq!(guests(&guest.open), Some(0));
    drop(guest.open);
    drop(guest.root);
    assert_eq!((host.live_objects(), guest.side.things()), (0, 0));
    assert_eq!(heph.things(), 1, "the root of the host's own connection");
}

/// For example, an object of another guest. The reference is ended, and the guest is not called.
#[test]
fn what_a_guest_never_sent_is_not_given_back_to_it() {
    let (host, heph, _waiting) = host();
    let [one, other] = ["one", "other"].map(|name| guest(&host, &heph, name));
    let mut twice = other.root.call(TWICE, &[], Refs::none()).expect("two").refs;
    let theirs = Refs::from([twice.take(0).expect("an object")]);
    drop(twice);
    assert_eq!(other.side.things(), 2);
    let said = text(one.root.call(KEEP, &[], theirs));
    assert!(
        said.starts_with("error: the plugin's host cannot"),
        "{said}"
    );
    assert_eq!(other.side.things(), 1);
    assert_eq!(one.side.kept.lock().unwrap().len(), 0);

    let root = Refs::from([Ref::Remote(other.root)]);
    let said = text(block_on(one.root.start(KEEP, &[], root)));
    assert!(
        said.starts_with("error: the plugin's host cannot"),
        "{said}"
    );
    assert_eq!(text(one.root.call(WHO, &[], Refs::none())), "one");
}

#[test]
fn every_cancel_arrives() {
    let (host, heph, _waiting) = host();
    let guest = guest(&host, &heph, "guest");
    let mut running = guest.root.start(STUBBORN, &[], Refs::none());
    running.cancel(b"");
    assert!(poll_once(&mut running).is_pending());
    assert!(poll_once(&mut running).is_pending());
    assert_eq!(guest.side.log(), [""], "once");
    running.cancel(b"one");
    assert!(poll_once(&mut running).is_pending());
    running.cancel(b"two");
    let Poll::Ready(stopped) = poll_once(&mut running) else {
        panic!("the second one did not arrive")
    };
    assert_eq!(text(stopped), "two");
    assert_eq!(guest.side.log(), ["one", "two"]);
}

#[test]
fn a_dropped_call_ends_in_the_guest() {
    let (host, heph, _waiting) = host();
    let guest = guest(&host, &heph, "guest");
    let mut twice = guest.root.call(TWICE, &[], Refs::none()).expect("two").refs;
    let thing = twice.take_remote(0).expect("an object");
    let mut running = thing.start(GATE, &[], Refs::none());
    assert!(poll_once(&mut running).is_pending());
    drop((thing, twice));
    assert_eq!(guest.side.things(), 2, "the op has it");
    drop(running);
    assert_eq!(guest.side.things(), 1);
}

/// The guest's side wakes a future that heph waits for, and heph's side one that the guest waits for.
#[test]
fn a_wake_from_another_thread_arrives() {
    let (host, heph, waiting) = host();
    let guest = guest(&host, &heph, "guest");
    for (op, waiting, at, says) in [
        (GATE, &guest.waiting, &guest.side, "guest"),
        (ASK, &waiting, &heph, "heph"),
    ] {
        thread::scope(|threads| {
            let answer = threads.spawn(|| text(block_on(guest.root.start(op, &[], Refs::none()))));
            waiting.recv().expect("it waits");
            at.open_gate();
            assert_eq!(answer.join().expect("an answer"), says);
        });
    }
}

/// Only a one-way op may be sent from inside a call, and the relay does not know which ops are one-way.
#[test]
fn a_one_way_op_crosses_from_inside_a_call() {
    let (host, heph, _waiting) = host();
    let guest = guest(&host, &heph, "guest");
    guest.root.notify(LOG, b"to the guest");
    assert_eq!(guest.side.log(), ["to the guest"]);
    guest
        .root
        .call(LOG_BACK, b"called", Refs::none())
        .expect("sent");
    drop(guest.root.start(LOG_BACK, b"started", Refs::none()));
    assert_eq!(heph.log(), ["called", "started"]);
}

/// The calls do not answer `HEPH_GONE`: that would mean that the host is gone.
#[test]
fn a_guest_that_is_gone_is_an_error_of_its_calls_alone() {
    let (host, heph, _waiting) = host();
    let [one, other] = ["one", "other"].map(|name| guest(&host, &heph, name));
    drop(one.open.lock().unwrap().take());
    let why = "error: the plugin's host cannot pass it on: the plugin connection is closed";
    assert_eq!(text(one.root.call(WHO, &[], Refs::none())), why);
    assert_eq!(text(block_on(one.root.start(GATE, &[], Refs::none()))), why);
    assert_eq!(text(other.root.call(WHO, &[], Refs::none())), "other");
}

#[test]
fn an_op_that_the_guest_does_not_know_stays_one() {
    let (host, heph, _waiting) = host();
    let guest = guest(&host, &heph, "guest");
    let called = guest.root.call(99, &[], Refs::none());
    assert!(matches!(called, Err(Failure::NoSuchOp)), "{called:?}");
    let started = block_on(guest.root.start(99, &[], Refs::none()));
    assert!(matches!(started, Err(Failure::NoSuchOp)), "{started:?}");
}
