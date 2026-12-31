//! The header's rules, over the real tables. Both sides are Rust in this
//! process, so Miri runs all of it.
//!
//! Two kinds of peer: [`Thing`]s, written like any plugin or host, and [`RawPeer`],
//! which speaks the C layer by hand and writes down every reference, release
//! and drop it sees.
#![allow(
    clippy::map_err_ignore,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result,
    reason = "the objects below are test code, though clippy only exempts #[test] functions"
)]

use super::raw::*;
use super::{Entry, accept};
use crate::link::*;
use std::collections::HashMap;
use std::ffi::c_void;
use std::pin::pin;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;

const ECHO: u32 = 1;
const NEW: u32 = 2;
const PANIC: u32 = 3;
const HANG: u32 = 4;
const KEEP: u32 = 5;
const BACK: u32 = 6;
/// Runs what the test put into [`State::inside`], also as a `start`.
const INSIDE: u32 = 7;
const NOTIFY_BACK: u32 = 8;
const LOG: u32 = 9;
const PANIC_LATER: u32 = 10;
const GATE: u32 = 11;
const CLOSE: u32 = 12;
const PANICKY: u32 = 13;

/// What a test and the objects of one side share.
#[derive(Default)]
struct State {
    things: AtomicUsize,
    log: Mutex<Vec<String>>,
    kept: Mutex<Vec<Ref>>,
    peer: Mutex<Option<Peer>>,
    open: AtomicBool,
    gate: Mutex<Option<Waker>>,
    connection: Mutex<Option<Connection>>,
    inside: Mutex<Option<Inside>>,
}

type Inside = Box<dyn FnOnce(Peer) + Send>;

impl State {
    fn inside(&self, f: impl FnOnce(Peer) + Send + 'static) {
        *self.inside.lock().unwrap() = Some(Box::new(f));
    }
    fn things(&self) -> usize {
        self.things.load(SeqCst)
    }
    fn peer(&self) -> Peer {
        self.peer.lock().unwrap().expect("called once before")
    }
    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }
    /// Lets the futures of `GATE` finish.
    fn open_gate(&self) {
        self.open.store(true, SeqCst);
        let waker = self.gate.lock().unwrap().take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

struct Thing(Arc<State>);

impl Thing {
    fn new(state: &Arc<State>) -> Arc<Self> {
        state.things.fetch_add(1, SeqCst);
        Arc::new(Self(state.clone()))
    }
}

impl Drop for Thing {
    fn drop(&mut self) {
        self.0.things.fetch_sub(1, SeqCst);
    }
}

struct Panicky;
impl Object for Panicky {}
impl Drop for Panicky {
    fn drop(&mut self) {
        panic!("in a drop");
    }
}

impl Object for Thing {
    fn call(&self, op: u32, request: Request<'_>, peer: Peer) -> Outcome {
        self.0.peer.lock().unwrap().get_or_insert(peer);
        match op {
            ECHO => Ok(Message::new(request.data.to_vec(), request.refs)),
            NEW => Ok(Message::new(vec![], [Ref::Local(Thing::new(&self.0))])),
            PANICKY => Ok(Message::new(vec![], [Ref::Local(Arc::new(Panicky))])),
            PANIC => panic!("in a call"),
            KEEP => {
                let mut refs = request.refs;
                self.0.kept.lock().unwrap().extend(refs.take(0));
                Ok(Message::default())
            }
            INSIDE => {
                let inside = self.0.inside.lock().unwrap().take();
                inside.expect("set by the test")(peer);
                Ok(Message::default())
            }
            NOTIFY_BACK => {
                peer.notify(LOG, request.data);
                Ok(Message::default())
            }
            LOG => {
                let text = String::from_utf8_lossy(request.data).into_owned();
                self.0.log.lock().unwrap().push(text);
                Ok(Message::default())
            }
            CLOSE => {
                drop(self.0.connection.lock().unwrap().take());
                Ok(Message::default())
            }
            _ => Err(Refusal::NoSuchOp),
        }
    }

    fn start(self: Arc<Self>, op: u32, request: Request<'_>, cx: &Start) -> Started {
        let peer = cx.peer();
        self.0.peer.lock().unwrap().get_or_insert(peer);
        let data = request.data.to_vec();
        match op {
            HANG => {
                let cancel = cx.cancel();
                Started::future(async move {
                    let why = cancel.cancelled().await;
                    Err(Refusal::Error(why.to_vec().into()))
                })
            }
            BACK => Started::future(async move {
                let refs = request_refs(&self.0);
                peer.start(ECHO, &data, refs)
                    .await
                    .map_err(|_| Refusal::NoSuchOp)
            }),
            GATE => Started::future(async move {
                std::future::poll_fn(|cx| {
                    *self.0.gate.lock().unwrap() = Some(cx.waker().clone());
                    match self.0.open.load(SeqCst) {
                        true => Poll::Ready(()),
                        false => Poll::Pending,
                    }
                })
                .await;
                Ok(data.into())
            }),
            PANIC_LATER => Started::future(async { panic!("in a poll") }),
            _ => Started::Ready(self.call(op, request, peer)),
        }
    }
}

fn request_refs(state: &Arc<State>) -> Refs {
    Refs::from([Ref::Local(Thing::new(state))])
}

fn error(text: &str) -> Vec<u8> {
    format!("error: {text}").into()
}

/// The states of plugins, by hello: `accept` has nothing else to find one with.
static STATES: LazyLock<Mutex<HashMap<u64, Arc<State>>>> = LazyLock::new(Mutex::default);

struct ThingPlugin;
impl Plugin for ThingPlugin {
    fn accept(hello: &[u8], link: Link, _: PortFns) -> Answer {
        assert_eq!(link, Link::C { layer: 1 });
        let state = <[u8; 8]>::try_from(hello)
            .ok()
            .and_then(|key| STATES.lock().unwrap().remove(&u64::from_le_bytes(key)))
            .expect("a hello of this test");
        Answer {
            hello: b"welcome".to_vec(),
            root: Some(Thing::new(&state)),
        }
    }
    fn refuse(why: &str) -> Vec<u8> {
        why.into()
    }
    fn error(text: &str) -> Vec<u8> {
        error(text)
    }
}

fn hello(state: &Arc<State>) -> [u8; 8] {
    static KEY: AtomicU64 = AtomicU64::new(0);
    let key = KEY.fetch_add(1, SeqCst);
    STATES.lock().unwrap().insert(key, state.clone());
    key.to_le_bytes()
}

/// A connection with a [`Thing`] at each end.
fn pair() -> (Connection, Arc<State>, Arc<State>) {
    let (host, plugin) = (Arc::new(State::default()), Arc::new(State::default()));
    let connected = Entry::of::<ThingPlugin>()
        .connect(&hello(&plugin), Thing::new(&host), error)
        .expect("connected");
    assert_eq!(&connected.hello[..], b"welcome");
    (connected.connection, host, plugin)
}

struct Unpark(thread::Thread, AtomicUsize);
impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.1.fetch_add(1, SeqCst);
        self.0.unpark();
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(Unpark(thread::current(), AtomicUsize::new(0))));
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
            return out;
        }
        thread::park();
    }
}

fn counter() -> (Arc<Unpark>, Waker) {
    let count = Arc::new(Unpark(thread::current(), AtomicUsize::new(0)));
    (count.clone(), Waker::from(count))
}

fn poll_once(future: &mut ReplyFuture, waker: &Waker) -> Poll<Result<Message, Failure>> {
    std::pin::Pin::new(future).poll(&mut Context::from_waker(waker))
}

fn new_thing(peer: Peer) -> Remote {
    let mut reply = peer.call(NEW, &[], Refs::none()).expect("a thing");
    reply.refs.take_remote(0).expect("a reference")
}

fn text(failure: Result<Message, Failure>) -> String {
    match failure {
        Err(Failure::Error(message)) => String::from_utf8_lossy(&message.data).into_owned(),
        other => panic!("not an error: {other:?}"),
    }
}

// ---- A peer that speaks the C layer by hand.

/// `op` of the raw peer: this status, or a reply.
const RAW_OK: u32 = 1000;
const RAW_ERR: u32 = 1001;
/// The reference in the raw peer's replies.
const RAW_REF: u64 = 77;
const BACKWARDS: u64 = 1 << 63;

#[derive(Default)]
struct RawPeer {
    log: Mutex<Vec<String>>,
}

impl RawPeer {
    fn note(&self, what: String) {
        self.log.lock().unwrap().push(what);
    }
    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }
    fn port(&self) -> HephPort {
        static VT: HephPortVt = HephPortVt {
            size: size_of::<HephPortVt>(),
            call: raw_call,
            start: raw_start,
            release: raw_release,
        };
        HephPort {
            ctx: (&raw const *self).cast_mut().cast(),
            vt: &raw const VT,
        }
    }
    /// heph's end of a connection to this peer.
    fn as_plugin(&self, root: Arc<dyn Object>) -> Connection {
        *TO_ACCEPT.lock().unwrap_or_else(|e| e.into_inner()) = Some(SendPort(self.port()));
        // SAFETY: `raw_connect` keeps the rules.
        let entry = unsafe { Entry::new(raw_connect) };
        entry
            .connect(b"", root, error)
            .expect("connected")
            .connection
    }
}

struct SendPort(HephPort);
// SAFETY: a `RawPeer` is `Sync`.
unsafe impl Send for SendPort {}
static TO_ACCEPT: Mutex<Option<SendPort>> = Mutex::new(None);
/// One raw connect at a time, since the entry gets its peer from a static.
static CONNECTING: Mutex<()> = Mutex::new(());

unsafe extern "C" fn raw_connect(
    _: *const HephMsg,
    _: HephPort,
    _: *mut HephMsg,
    plugin: *mut HephPort,
) -> i32 {
    let port = TO_ACCEPT.lock().unwrap().take().expect("a peer").0;
    // SAFETY: the host's, zeroed.
    unsafe { plugin.write(port) };
    0
}

unsafe fn raw_peer<'a>(ctx: *mut c_void) -> &'a RawPeer {
    // SAFETY: from `port`, whose peer outlives the test's connection.
    unsafe { &*ctx.cast_const().cast::<RawPeer>() }
}

/// A reply whose memory notes its release.
struct RawReplyMemory {
    peer: *const RawPeer,
    data: [u8; 5],
    objs: [u64; 1],
}

unsafe extern "C" fn raw_release_reply(message: *mut HephMsg) {
    // SAFETY: called with the struct that `raw_answer` filled, once.
    let owner = unsafe { (*message).owner };
    // SAFETY: as above.
    let memory = unsafe { Box::from_raw(owner.cast::<RawReplyMemory>()) };
    // SAFETY: the peer outlives its replies.
    unsafe { &*memory.peer }.note("reply released".into());
}

unsafe fn raw_answer(peer: &RawPeer, op: u32, reply: *mut HephMsg) -> i32 {
    if op != RAW_OK && op != RAW_ERR {
        return op as i32;
    }
    let memory = Box::into_raw(Box::new(RawReplyMemory {
        peer,
        data: *b"reply",
        objs: [RAW_REF],
    }));
    // SAFETY: just made.
    let held = unsafe { &*memory };
    let message = HephMsg {
        data: held.data.as_ptr(),
        len: held.data.len(),
        objs: held.objs.as_ptr(),
        nobjs: 1,
        owner: memory.cast(),
        release: Some(raw_release_reply),
    };
    // SAFETY: the caller's zeroed reply.
    unsafe { reply.write(message) };
    if op == RAW_OK { HEPH_OK } else { HEPH_ERR }
}

unsafe fn note_refs(peer: &RawPeer, req: *const HephMsg) {
    // SAFETY: a request is valid for the call.
    let req = unsafe { &*req };
    for i in 0..req.nobjs {
        // SAFETY: as above.
        let at = unsafe { req.objs.add(i) };
        // SAFETY: as above.
        let id = unsafe { at.read() };
        peer.note(match id & BACKWARDS {
            0 => "got a reference".to_string(),
            _ => format!("got {} back", id & !BACKWARDS),
        });
    }
}

unsafe extern "C" fn raw_call(
    ctx: *mut c_void,
    _: u64,
    op: u32,
    req: *const HephMsg,
    reply: *mut HephMsg,
) -> i32 {
    // SAFETY: a port of ours.
    let peer = unsafe { raw_peer(ctx) };
    // SAFETY: valid for this call.
    unsafe { note_refs(peer, req) };
    // SAFETY: as above.
    unsafe { raw_answer(peer, op, reply) }
}

struct RawFuture {
    peer: *const RawPeer,
    op: u32,
}

unsafe extern "C" fn raw_start(
    ctx: *mut c_void,
    _: u64,
    op: u32,
    req: *const HephMsg,
) -> HephFuture {
    static VT: HephFutureVt = HephFutureVt {
        size: size_of::<HephFutureVt>(),
        poll: raw_poll,
        cancel: raw_cancel,
        drop: raw_drop,
    };
    // SAFETY: a port of ours.
    let peer = unsafe { raw_peer(ctx) };
    // SAFETY: valid for this call.
    unsafe { note_refs(peer, req) };
    HephFuture {
        data: Box::into_raw(Box::new(RawFuture { peer, op })).cast(),
        vt: &raw const VT,
    }
}

unsafe extern "C" fn raw_poll(data: *mut c_void, _: *const HephWaker, reply: *mut HephMsg) -> i32 {
    // SAFETY: a future of `raw_start`, not dropped yet.
    let future = unsafe { &*data.cast::<RawFuture>() };
    // SAFETY: the peer outlives its futures.
    let peer = unsafe { &*future.peer };
    peer.note("polled".into());
    // SAFETY: the caller's zeroed reply.
    unsafe { raw_answer(peer, future.op, reply) }
}

unsafe extern "C" fn raw_cancel(data: *mut c_void, _: *const HephMsg) {
    // SAFETY: as in `raw_poll`.
    let future = unsafe { &*data.cast::<RawFuture>() };
    // SAFETY: as in `raw_poll`.
    unsafe { &*future.peer }.note("cancelled".into());
}

unsafe extern "C" fn raw_drop(data: *mut c_void) {
    // SAFETY: once, by the caller.
    let future = unsafe { Box::from_raw(data.cast::<RawFuture>()) };
    // SAFETY: as in `raw_poll`.
    unsafe { &*future.peer }.note("dropped".into());
}

unsafe extern "C" fn raw_release(ctx: *mut c_void, obj: u64) {
    // SAFETY: a port of ours.
    let peer = unsafe { raw_peer(ctx) };
    peer.note(match obj {
        0 => "closed".to_string(),
        id => format!("released {id}"),
    });
}

/// Connects `peer` as the host of a [`ThingPlugin`] and gives back its port.
fn raw_host(peer: &RawPeer, state: &Arc<State>) -> HephPort {
    let key = hello(state);
    let greeting = HephMsg {
        data: key.as_ptr(),
        len: key.len(),
        ..HephMsg::EMPTY
    };
    let mut reply = HephMsg::EMPTY;
    let mut plugin = HephPort {
        ctx: null_mut(),
        vt: null(),
    };
    // SAFETY: the rules of the entry.
    let status = unsafe {
        accept::<ThingPlugin>(
            &raw const greeting,
            peer.port(),
            &raw mut reply,
            &raw mut plugin,
        )
    };
    assert_eq!(status, 0);
    end_reply(&mut reply);
    plugin
}

fn end_reply(reply: &mut HephMsg) {
    if let Some(release) = reply.release {
        // SAFETY: once.
        unsafe { release(reply) };
    }
    *reply = HephMsg::EMPTY;
}

fn raw_request(objs: &[u64]) -> HephMsg {
    HephMsg {
        objs: objs.as_ptr(),
        nobjs: objs.len(),
        ..HephMsg::EMPTY
    }
}

/// `call` on a port, by hand.
fn port_call(port: HephPort, obj: u64, op: u32, objs: &[u64]) -> (i32, HephMsg) {
    let mut reply = HephMsg::EMPTY;
    // SAFETY: the table lives until exit.
    let call = unsafe { (*port.vt).call };
    // SAFETY: the rules of `call`.
    let status = unsafe { call(port.ctx, obj, op, &raw_request(objs), &raw mut reply) };
    (status, reply)
}

fn port_release(port: HephPort, obj: u64) {
    // SAFETY: the table lives until exit.
    let release = unsafe { (*port.vt).release };
    // SAFETY: the rules of `release`.
    unsafe { release(port.ctx, obj) };
}

// ---- Ownership.

/// Request references pass whatever the status: the caller never ends them, and
/// keeps its own object for the peer until the close.
#[test]
fn own_request_references_pass_on_every_status() {
    let _one = CONNECTING.lock().unwrap();
    let (raw, state) = (RawPeer::default(), Arc::new(State::default()));
    let connection = raw.as_plugin(Thing::new(&state));
    let peer = connection.peer();
    let statuses = [RAW_OK, RAW_ERR, 2, 3, 4, 99];
    for (given, status) in statuses.into_iter().enumerate() {
        let mut reply = peer.call(RAW_OK, &[], Refs::none()).expect("ok");
        let theirs = reply.refs.take(0).expect("a reference");
        drop(reply);
        raw.log();
        let refs = Refs::from([Ref::Local(Thing::new(&state)), theirs]);
        let got = peer.call(status, &[], refs);
        let mut log = raw.log();
        assert_eq!(log.remove(0), "got a reference", "{status}");
        assert_eq!(log.remove(0), "got 77 back", "{status}");
        assert_eq!(log, [""; 0], "nothing is ended by the caller");
        drop(got);
        let had_reply = status == RAW_OK || status == RAW_ERR;
        let after: &[&str] = if had_reply {
            &["reply released", "released 77"]
        } else {
            &[]
        };
        assert_eq!(raw.log(), after, "{status}");
        assert_eq!(connection.live_objects(), given + 1);
    }
    connection.close();
    assert_eq!(raw.log(), ["closed"]);
    assert_eq!(state.things(), 0);
}

/// The served side ends every entry, whatever it answers.
#[test]
fn own_served_side_ends_every_reference() {
    let (raw, state) = (RawPeer::default(), Arc::new(State::default()));
    let port = raw_host(&raw, &state);
    for (obj, op, want) in [
        (0, LOG, HEPH_OK),
        (0, 999, HEPH_NO_SUCH_OP),
        (0, PANIC, HEPH_ERR),
        (12345, ECHO, HEPH_BAD_OBJECT),
    ] {
        let (status, mut reply) = port_call(port, obj, op, &[7, 8]);
        end_reply(&mut reply);
        assert_eq!(status, want);
        assert_eq!(raw.log(), ["released 7", "released 8"], "status {want}");
    }
    // One entry that names nothing fails the call, and the others are ended.
    let (status, _) = port_call(port, 0, ECHO, &[7, BACKWARDS | 555, 0, 8]);
    assert_eq!(status, HEPH_BAD_OBJECT);
    assert_eq!(raw.log(), ["released 7", "released 8"]);
    port_release(port, 0);
    assert_eq!(state.things(), 0);
}

/// An echo of the peer's own reference gives it back instead of releasing it.
#[test]
fn own_reference_given_back_is_not_released() {
    let (raw, state) = (RawPeer::default(), Arc::new(State::default()));
    let port = raw_host(&raw, &state);
    let (status, mut reply) = port_call(port, 0, ECHO, &[7]);
    assert_eq!((status, reply.nobjs), (HEPH_OK, 1));
    // SAFETY: a reply is valid until released.
    assert_eq!(unsafe { *reply.objs }, 7 | BACKWARDS);
    end_reply(&mut reply);
    assert_eq!(raw.log(), [""; 0]);
    port_release(port, 0);

    // And its owner finds the very object again.
    let (connection, host, _plugin) = pair();
    let mine = Thing::new(&host);
    let refs = Refs::from([Ref::Local(mine.clone())]);
    let mut reply = connection.peer().call(ECHO, &[], refs).expect("echo");
    let back: Arc<dyn std::any::Any + Send + Sync> = reply.refs.take_local(0).expect("mine");
    assert!(Arc::ptr_eq(
        &back.downcast::<Thing>().expect("a thing"),
        &mine
    ));
    assert_eq!(connection.live_objects(), 0);
}

/// With `GONE` the message's references have passed, and close ends what is left
/// of them: this side, which returns it, releases none.
#[test]
fn own_gone_touches_no_reference() {
    let _one = CONNECTING.lock().unwrap();
    let (raw, state) = (RawPeer::default(), Arc::new(State::default()));
    let conn = wire::Conn::open(wire::End::Heph, Thing::new(&state), error);
    let port = super::port::serve(conn);
    // SAFETY: a port that keeps the rules.
    let to_raw = unsafe { super::port::PeerPort::new(raw.port()) }.expect("whole");
    conn.set_transport(to_raw);
    conn.connection().close();
    assert_eq!(raw.log(), ["closed"]);
    let (status, reply) = port_call(port, 0, ECHO, &[7, BACKWARDS | 9]);
    assert_eq!((status, reply.release.is_none()), (HEPH_GONE, true));
    assert_eq!(port_call(port, 4711, ECHO, &[7]).0, HEPH_GONE, "any id");
    port_release(port, 4711);
    port_release(port, 0);
    assert_eq!(raw.log(), [""; 0]);
}

/// A reply outlives its future and its connection, and is released once, from
/// another thread.
#[test]
fn own_reply_outlives_future_and_connection() {
    let _one = CONNECTING.lock().unwrap();
    let (raw, state) = (RawPeer::default(), Arc::new(State::default()));
    let connection = raw.as_plugin(Thing::new(&state));
    let reply = block_on(connection.peer().start(RAW_OK, &[], Refs::none())).expect("ok");
    connection.close();
    assert_eq!(raw.log(), ["polled", "dropped", "closed"]);
    thread::scope(|s| {
        s.spawn(move || {
            assert_eq!(&reply.data[..], b"reply");
        });
    });
    // Its reference is void since the close, so it is not released any more.
    assert_eq!(raw.log(), ["reply released"]);
}

/// A reply that was ready but never polled passes nothing.
#[test]
fn own_ready_reply_never_polled_passes_nothing() {
    let (connection, _host, plugin) = pair();
    drop(connection.peer().start(NEW, &[], Refs::none()));
    assert_eq!(plugin.things(), 1, "the root alone");
}

/// Objects live until the last reference ends or the connection closes.
#[test]
fn own_object_is_freed_at_its_last_reference() {
    let (connection, host, plugin) = pair();
    let thing = new_thing(connection.peer());
    let other = new_thing(connection.peer());
    assert_eq!(plugin.things(), 3);
    // A started future keeps it alive by itself.
    let future = thing.start(GATE, b"x", Refs::none());
    drop(thing);
    assert_eq!(plugin.things(), 3);
    plugin.open_gate();
    block_on(future).expect("done");
    assert_eq!(plugin.things(), 2);
    connection.close();
    assert_eq!((host.things(), plugin.things()), (0, 0));
    assert!(matches!(
        other.call(ECHO, &[], Refs::none()),
        Err(Failure::Gone)
    ));
}

/// A reference of another connection is refused before anything passes.
#[test]
fn own_reference_of_another_connection_is_refused() {
    let (one, _h1, p1) = pair();
    let (two, h2, _p2) = pair();
    let foreign = new_thing(one.peer());
    let refs = Refs::from([Ref::Local(Thing::new(&h2)), Ref::Remote(foreign)]);
    assert!(matches!(
        two.peer().call(KEEP, &[], refs),
        Err(Failure::BadRef)
    ));
    assert_eq!((two.live_objects(), p1.things()), (0, 1), "both ended");
}

// ---- Statuses.

#[test]
fn status_each_is_a_failure_of_its_own() {
    let _one = CONNECTING.lock().unwrap();
    let raw = RawPeer::default();
    let connection = raw.as_plugin(Thing::new(&Arc::default()));
    let peer = connection.peer();
    let check = |status: u32, got: Result<Message, Failure>| {
        let as_expected = match status {
            RAW_OK => got.is_ok(),
            RAW_ERR => matches!(&got, Err(Failure::Error(m)) if &m.data[..] == b"reply"),
            2 => matches!(got, Err(Failure::NoSuchOp)),
            3 => matches!(got, Err(Failure::BadObject)),
            4 => matches!(got, Err(Failure::Gone)),
            other => matches!(got, Err(Failure::Unknown(s)) if s == other as i32),
        };
        assert!(as_expected, "status {status}");
    };
    for status in [RAW_OK, RAW_ERR, 2, 3, 4, 5, 1 << 30] {
        check(status, peer.call(status, &[], Refs::none()));
        check(status, block_on(peer.start(status, &[], Refs::none())));
    }
    // `PENDING` is no status of a `call`.
    let pending = peer.call(u32::MAX, &[], Refs::none());
    assert!(matches!(pending, Err(Failure::Unknown(-1))));
}

// ---- Futures and wakers.

#[test]
fn future_pending_then_woken() {
    let (connection, _host, plugin) = pair();
    let future = connection.peer().start(GATE, b"late", Refs::none());
    thread::scope(|s| {
        s.spawn(|| {
            while plugin.gate.lock().unwrap().is_none() {
                thread::yield_now();
            }
            plugin.open_gate();
        });
        assert_eq!(&block_on(future).expect("done").data[..], b"late");
    });
}

/// A wake during `poll`, a poll without a wake, and a newer waker in place of an
/// older one.
#[test]
fn future_wakes_the_newest_waker() {
    let (connection, _host, plugin) = pair();
    let mut future = connection.peer().start(GATE, &[], Refs::none());
    let ((old, old_waker), (new, new_waker)) = (counter(), counter());
    assert!(poll_once(&mut future, &old_waker).is_pending());
    assert!(poll_once(&mut future, &new_waker).is_pending(), "no wake");
    drop(old_waker);
    assert_eq!(Arc::strong_count(&old), 1, "the old clones are ended");
    plugin.open_gate();
    assert_eq!((old.1.load(SeqCst), new.1.load(SeqCst)), (0, 1));
    assert!(poll_once(&mut future, &new_waker).is_ready());
    drop((future, new_waker));
    // The object's own clone, of its last poll.
    drop(plugin.gate.lock().unwrap().take());
    assert_eq!(Arc::strong_count(&new), 1);
}

#[test]
fn future_cancelled_before_the_first_poll_and_twice() {
    let (connection, _host, _plugin) = pair();
    let peer = connection.peer();
    let mut early = peer.start(HANG, &[], Refs::none());
    early.cancel(b"early");
    assert_eq!(text(block_on(early)), "early");

    let mut twice = peer.start(HANG, &[], Refs::none());
    let (count, waker) = counter();
    assert!(poll_once(&mut twice, &waker).is_pending());
    twice.cancel(b"one");
    assert_eq!(count.1.load(SeqCst), 1, "stopping wakes");
    twice.cancel(b"two");
    let Poll::Ready(stopped) = poll_once(&mut twice, &waker) else {
        panic!("one poll after a cancel is enough here")
    };
    assert_eq!(text(stopped), "two");
    assert!(
        matches!(
            poll_once(&mut twice, &waker),
            Poll::Ready(Err(Failure::Gone))
        ),
        "polled after its answer"
    );
}

/// The caller polls once after a `cancel`, then only drops.
#[test]
fn future_functions_are_called_as_the_rules_say() {
    let _one = CONNECTING.lock().unwrap();
    let raw = RawPeer::default();
    let connection = raw.as_plugin(Thing::new(&Arc::default()));
    let mut future = connection.peer().start(2, &[], Refs::none());
    future.cancel(b"");
    assert!(poll_once(&mut future, Waker::noop()).is_ready());
    future.cancel(b"too late");
    assert!(poll_once(&mut future, Waker::noop()).is_ready());
    drop(future);
    assert_eq!(raw.log(), ["cancelled", "polled", "dropped"]);
    drop(connection.peer().start(2, &[], Refs::none()));
    assert_eq!(raw.log(), ["dropped"], "abandoned before the first poll");
}

/// The close wakes a future of heph that the plugin still holds, and the future
/// says `GONE`. One that is polled for the first time after the close says it too.
#[test]
fn future_pending_wakes_at_close() {
    let (connection, _host, plugin) = pair();
    connection.peer().notify(LOG, b"");
    let to_host = plugin.peer();
    let mut pending = to_host.start(HANG, &[], Refs::none());
    let mut unpolled = to_host.start(HANG, &[], Refs::none());
    let (count, waker) = counter();
    assert!(poll_once(&mut pending, &waker).is_pending());
    connection.close();
    assert_eq!(count.1.load(SeqCst), 1);
    for future in [&mut pending, &mut unpolled] {
        let polled = poll_once(future, &waker);
        assert!(matches!(polled, Poll::Ready(Err(Failure::Gone))));
    }
    drop((pending, unpolled, waker));
    assert_eq!(Arc::strong_count(&count), 1, "every clone is ended");
}

#[test]
fn future_dropped_before_and_after_completion() {
    let (connection, _host, plugin) = pair();
    let (count, waker) = counter();
    let mut abandoned = connection.peer().start(GATE, &[], Refs::none());
    assert!(poll_once(&mut abandoned, &waker).is_pending());
    drop(abandoned);
    // The object kept a clone, as an op's own thread would. It still works.
    plugin.open_gate();
    assert_eq!(count.1.load(SeqCst), 1);
    let mut done = connection.peer().start(ECHO, &[], Refs::none());
    assert!(poll_once(&mut done, &waker).is_ready());
    drop((done, waker));
    assert_eq!(Arc::strong_count(&count), 1);
}

/// What the waking thread wrote is seen by the poll that follows. The atomics
/// of the test are relaxed, so only the wake can carry it.
#[test]
fn future_wake_carries_what_was_written() {
    struct Cell(std::cell::UnsafeCell<u32>);
    // SAFETY: written before the wake, read after it.
    unsafe impl Sync for Cell {}
    struct Write;
    impl Object for Write {
        fn start(self: Arc<Self>, _: u32, _: Request<'_>, _: &Start) -> Started {
            let cell = Arc::new((Cell(std::cell::UnsafeCell::new(0)), AtomicBool::new(false)));
            let mut asked = false;
            Started::future(std::future::poll_fn(move |cx| {
                if !std::mem::replace(&mut asked, true) {
                    let (cell, waker) = (cell.clone(), cx.waker().clone());
                    thread::spawn(move || {
                        // SAFETY: nobody reads before the wake.
                        unsafe { *cell.0.0.get() = 42 };
                        waker.wake();
                    });
                    return Poll::Pending;
                }
                // SAFETY: this poll follows the wake.
                assert_eq!(unsafe { *cell.0.0.get() }, 42);
                Poll::Ready(Ok(Message::default()))
            }))
        }
    }
    struct WritePlugin;
    impl Plugin for WritePlugin {
        fn accept(_: &[u8], _: Link, _: PortFns) -> Answer {
            let root: Arc<dyn Object> = Arc::new(Write);
            Answer {
                hello: vec![],
                root: Some(root),
            }
        }
        fn refuse(why: &str) -> Vec<u8> {
            why.into()
        }
        fn error(text: &str) -> Vec<u8> {
            error(text)
        }
    }
    let host = Thing::new(&Arc::default());
    let connected = Entry::of::<WritePlugin>()
        .connect(b"", host, error)
        .expect("connected");
    for _ in 0..if cfg!(miri) { 5 } else { 200 } {
        // An executor that polls only after its wake.
        let mut future = connected.connection.peer().start(0, &[], Refs::none());
        let woken = Arc::new(Unpark(thread::current(), AtomicUsize::new(0)));
        let waker = Waker::from(woken.clone());
        assert!(poll_once(&mut future, &waker).is_pending());
        while woken.1.load(SeqCst) == 0 {
            thread::park();
        }
        assert!(poll_once(&mut future, &waker).is_ready());
    }
}

// ---- Connections and re-entry.

#[test]
fn connection_two_at_once_are_independent() {
    let (one, _h1, p1) = pair();
    let (two, _h2, p2) = pair();
    let (a, b) = (new_thing(one.peer()), new_thing(two.peer()));
    one.close();
    assert_eq!((p1.things(), p2.things()), (0, 2));
    assert!(matches!(
        a.call(ECHO, &[], Refs::none()),
        Err(Failure::Gone)
    ));
    assert_eq!(
        &b.call(ECHO, b"on", Refs::none()).expect("on").data[..],
        b"on"
    );
}

#[test]
fn connection_closed_before_any_call() {
    let (connection, host, plugin) = pair();
    connection.close();
    assert_eq!((host.things(), plugin.things()), (0, 0));
}

/// The close waits for the last future, and references are still ended while it
/// waits.
#[test]
fn connection_closes_after_the_last_future() {
    let _one = CONNECTING.lock().unwrap();
    let raw = RawPeer::default();
    let connection = raw.as_plugin(Thing::new(&Arc::default()));
    let peer = connection.peer();
    let mut reply = peer.call(RAW_OK, &[], Refs::none()).expect("ok");
    let theirs = reply.refs.take(0);
    drop(reply);
    let future = peer.start(2, &[], Refs::none());
    connection.close();
    assert!(matches!(
        peer.call(RAW_OK, &[], Refs::none()),
        Err(Failure::Gone)
    ));
    drop(theirs);
    assert_eq!(raw.log(), ["reply released", "released 77"]);
    drop(future);
    assert_eq!(raw.log(), ["dropped", "closed"]);
}

/// The close comes from inside a call that the plugin is making.
#[test]
fn connection_closed_inside_a_plugins_call() {
    let (connection, host, plugin) = pair();
    connection.peer().notify(LOG, b"");
    *host.connection.lock().unwrap() = Some(connection);
    let refs = Refs::from([Ref::Local(Thing::new(&plugin))]);
    plugin.peer().call(CLOSE, &[], refs).expect("it finishes");
    assert_eq!((host.things(), plugin.things()), (0, 0));
    let gone = plugin.peer().call(ECHO, &[], Refs::none());
    assert!(matches!(gone, Err(Failure::Gone)));
}

/// The plugin's threads and heph's use the connection while it closes.
#[test]
fn connection_close_races_with_both_sides() {
    let (rounds, turns) = if cfg!(miri) { (3, 6) } else { (300, 40) };
    for round in 0..rounds {
        let (connection, host, plugin) = pair();
        connection.peer().notify(LOG, b"");
        let (to_host, to_plugin) = (plugin.peer(), connection.peer());
        thread::scope(|s| {
            for (peer, mine) in [
                (to_host, &plugin),
                (to_host, &plugin),
                (to_plugin, &host),
                (to_plugin, &host),
            ] {
                s.spawn(move || {
                    let mut held = Vec::new();
                    for i in 0..turns {
                        let refs = request_refs(mine);
                        match i % 4 {
                            0 => held.extend(
                                peer.call(NEW, &[], refs)
                                    .and_then(|mut r| {
                                        r.refs.take_remote(0).map_err(|_| Failure::Gone)
                                    })
                                    .ok(),
                            ),
                            1 => drop(peer.call(ECHO, &[], refs)),
                            2 => {
                                let mut future = peer.start(HANG, &[], refs);
                                drop(poll_once(&mut future, Waker::noop()));
                            }
                            _ => drop(held.pop()),
                        }
                    }
                });
            }
            for _ in 0..round % 20 {
                thread::yield_now();
            }
            connection.close();
        });
        assert_eq!((host.things(), plugin.things()), (0, 0), "round {round}");
    }
}

/// A port table that is short, or lacks a function, is a broken peer.
#[test]
fn connection_with_a_broken_table_is_refused() {
    let whole = [
        size_of::<HephPortVt>(),
        raw_call as *const () as usize,
        raw_start as *const () as usize,
        raw_release as *const () as usize,
    ];
    let peer = RawPeer::default();
    let check = |table: &[usize; 4]| {
        let port = HephPort {
            ctx: peer.port().ctx,
            vt: table.as_ptr().cast(),
        };
        // SAFETY: a table that starts with a size, alive during the call.
        unsafe { super::port::PeerPort::new(port) }.is_ok()
    };
    assert!(check(&whole));
    for (slot, bad) in [(0, 31), (0, 0), (1, 0), (2, 0), (3, 0)] {
        let mut table = whole;
        table[slot] = bad;
        assert!(!check(&table), "slot {slot} is {bad}");
    }
    // The plugin's side refuses the host's port in its hello, and gives none back.
    let greeting = HephMsg::EMPTY;
    let mut reply = HephMsg::EMPTY;
    let mut plugin = HephPort {
        ctx: null_mut(),
        vt: null(),
    };
    let host = plugin;
    // SAFETY: the rules of the entry, but for the host's port, which has no table.
    let status = unsafe {
        accept::<ThingPlugin>(&raw const greeting, host, &raw mut reply, &raw mut plugin)
    };
    assert!(status != 0 && plugin.vt.is_null() && reply.len > 0);
    end_reply(&mut reply);
}

/// A plugin's future may use everything on heph's side, heph's reply included.
#[test]
fn reentry_poll_may_call_back() {
    let (connection, _host, plugin) = pair();
    let reply = block_on(connection.peer().start(BACK, b"round", Refs::none())).expect("back");
    assert_eq!((&reply.data[..], reply.refs.len()), (&b"round"[..], 1));
    drop(reply);
    assert_eq!(plugin.things(), 1);
}

/// All that may be used of the other side from a `poll` and a thread of one's own.
fn use_all_of(peer: Peer) {
    let kept = peer.call(NEW, &[], Refs::none()).expect("a call");
    let mut future = peer.start(ECHO, &[], Refs::none());
    assert!(poll_once(&mut future, Waker::noop()).is_ready());
    peer.start(HANG, &[], Refs::none()).cancel(b"why");
    drop(kept);
}

/// `answer` is the error of an op that made a call where none is allowed.
fn assert_told(what: &str, answer: Result<Message, Failure>) {
    let error = text(answer);
    let told = error.contains("hand the work over first, then call");
    assert!(told, "{what}: {error}");
}

/// A one-way op may be sent from inside a `call` or a `start`. Everything else
/// may not, and the op that does it fails, in every build.
#[test]
fn reentry_call_may_only_notify() {
    let (connection, host, plugin) = pair();
    let peer = connection.peer();
    peer.call(NOTIFY_BACK, b"line", Refs::none()).expect("ok");
    assert_eq!(host.log(), ["line"]);
    type Uses = fn(Peer, ReplyFuture);
    let uses: [(&str, Uses); 4] = [
        ("call", |peer, _| drop(peer.call(ECHO, &[], Refs::none()))),
        ("start", |peer, _| drop(peer.start(ECHO, &[], Refs::none()))),
        ("poll", |_, mut future| {
            drop(poll_once(&mut future, Waker::noop()));
        }),
        ("cancel", |_, mut future| future.cancel(b"why")),
    ];
    for (name, uses) in uses {
        let set = || {
            // Of a thread of the plugin's own, this one.
            let running = plugin.peer().start(HANG, &[], Refs::none());
            plugin.inside(move |peer| uses(peer, running));
        };
        set();
        assert_told(name, peer.call(INSIDE, &[], Refs::none()));
        set();
        assert_told(name, block_on(peer.start(INSIDE, &[], Refs::none())));
        peer.call(ECHO, &[], Refs::none())
            .expect("the mark is gone");
    }
}

/// The rule binds the connection and the thread. heph runs a plugin from inside
/// what another one called, and may be back at the first from there.
#[test]
fn reentry_binds_one_connection_and_one_thread() {
    let ((one, _, first), (other, _, second)) = (pair(), pair());
    let (one, other) = (one.peer(), other.peer());
    let answers: [fn(Peer) -> Result<Message, Failure>; 2] = [
        |peer| peer.call(INSIDE, &[], Refs::none()),
        |peer| block_on(peer.start(INSIDE, &[], Refs::none())),
    ];
    for answer in answers {
        first.inside(move |peer| {
            use_all_of(other);
            let handed_over = thread::spawn(move || use_all_of(peer));
            handed_over.join().expect("a thread of its own");
        });
        answer(one).expect("allowed");

        let second = second.clone();
        first.inside(move |peer| {
            second.inside(move |_| drop(peer.call(ECHO, &[], Refs::none())));
            assert_told("behind another", other.call(INSIDE, &[], Refs::none()));
        });
        answer(one).expect("the error was the inner one's");
    }
}

/// A waker only schedules. What it calls on its own connection does not arrive.
#[test]
fn reentry_from_a_waker_does_not_arrive() {
    struct Calls(Peer, AtomicBool);
    impl Wake for Calls {
        fn wake(self: Arc<Self>) {
            use_all_of(self.0);
            self.1.store(true, SeqCst);
        }
    }
    let ((connection, _, plugin), (other, _, _)) = (pair(), pair());
    for (peer, arrives) in [(connection.peer(), false), (other.peer(), true)] {
        plugin.open.store(false, SeqCst);
        let calls = Arc::new(Calls(peer, AtomicBool::new(false)));
        let waker = Waker::from(calls.clone());
        let mut future = connection.peer().start(GATE, &[], Refs::none());
        assert!(poll_once(&mut future, &waker).is_pending());
        plugin.open_gate();
        assert_eq!(calls.1.load(SeqCst), arrives);
        assert!(poll_once(&mut future, &waker).is_ready());
    }
}

// ---- Panics.

#[test]
fn panic_in_an_op_or_a_poll_is_an_error() {
    let (connection, _host, plugin) = pair();
    let peer = connection.peer();
    let refs = || Refs::from([Ref::Local(Thing::new(&_host))]);
    assert_eq!(text(peer.call(PANIC, &[], refs())), "error: in a call");
    assert_eq!(
        text(block_on(peer.start(PANIC, &[], refs()))),
        "error: in a call"
    );
    assert_eq!(
        text(block_on(peer.start(PANIC_LATER, &[], refs()))),
        "error: in a poll"
    );
    assert_eq!(connection.live_objects(), 0);
    assert_eq!(plugin.things(), 1);
}

#[test]
fn panic_in_a_release_stays_on_its_side() {
    let (connection, _host, _plugin) = pair();
    let peer = connection.peer();
    let make = || peer.call(PANICKY, &[], Refs::none()).expect("made");
    drop(make());
    let kept = make();
    peer.call(ECHO, &[], Refs::none()).expect("still works");
    connection.close();
    drop(kept);
}

#[test]
fn panic_in_a_waker_or_an_encoder_stays_on_its_side() {
    struct Bad;
    impl Wake for Bad {
        fn wake(self: Arc<Self>) {
            panic!("in a waker");
        }
    }
    let (connection, _host, plugin) = pair();
    let mut future = connection.peer().start(GATE, &[], Refs::none());
    let waker = Waker::from(Arc::new(Bad));
    assert!(poll_once(&mut future, &waker).is_pending());
    plugin.open_gate();
    assert!(poll_once(&mut future, &waker).is_ready());

    let conn = wire::Conn::open(wire::End::Plugin, Thing::new(&plugin), |_| panic!("again"));
    let reply = conn.serve_call(0, PANIC, &[], &[]);
    assert_eq!((reply.status, reply.data.len()), (wire::Status::ERR, 0));
    conn.close();
}

#[test]
fn panic_while_connecting_is_a_refusal() {
    // A hello that no test registered.
    let root = Thing::new(&Arc::default());
    let refused = Entry::of::<ThingPlugin>().connect(b"?", root, error);
    let Err(ConnectError::Refused { hello }) = refused else {
        panic!("connected")
    };
    assert!(hello.starts_with(b"the plugin panicked while it was connecting: "));
}
