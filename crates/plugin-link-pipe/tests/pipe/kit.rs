//! What the tests share: objects that do as they are told, streams, and time
//! limits.
#![expect(
    clippy::map_err_ignore,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result,
    clippy::unwrap_used,
    reason = "test code, though clippy only exempts #[test] functions"
)]

use plugin_abi::capi::Entry;
use plugin_abi::link::*;
use plugin_link_pipe::{Ended, Running, connect, serve};
use std::cell::UnsafeCell;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Far more than any test needs, on a machine that is busy with others.
const LIMIT: Duration = Duration::from_secs(120);

/// Runs a test that would hang if it failed.
pub fn limit(test: impl FnOnce() + Send + 'static) {
    let (done, over) = mpsc::channel::<()>();
    let test = thread::spawn(move || {
        let _done = done;
        test();
    });
    // It never sends, so this ends when the test does.
    if over.recv_timeout(LIMIT) == Err(RecvTimeoutError::Timeout) {
        panic!("it did not end within {LIMIT:?}");
    }
    if let Err(panic) = test.join() {
        std::panic::resume_unwind(panic);
    }
}

/// Waits for what the other side does on its own time.
#[track_caller]
pub fn eventually(what: &str, mut is_so: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_so() {
        assert!(start.elapsed() < LIMIT / 2, "never came: {what}");
        thread::sleep(Duration::from_micros(200));
    }
}

// ---- Streams.

/// Bytes from one thread to another, like a pipe, with room for only so many.
pub fn stream(room: usize) -> (Out, In) {
    let stream = Arc::new(Stream {
        state: Mutex::new((VecDeque::new(), true)),
        changed: Condvar::new(),
        room,
    });
    (Out(stream.clone()), In(stream))
}

struct Stream {
    /// The second is whether both ends are there.
    state: Mutex<(VecDeque<u8>, bool)>,
    changed: Condvar,
    room: usize,
}

pub struct Out(Arc<Stream>);
pub struct In(Arc<Stream>);

impl Stream {
    fn end(&self) {
        self.state.lock().unwrap().1 = false;
        self.changed.notify_all();
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        self.0.end();
    }
}

impl Drop for In {
    fn drop(&mut self) {
        self.0.end();
    }
}

impl Write for Out {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let state = self.0.state.lock().unwrap();
        let full = |state: &mut (VecDeque<u8>, bool)| state.1 && state.0.len() >= self.0.room;
        let mut state = self.0.changed.wait_while(state, full).unwrap();
        if !state.1 {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let count = bytes.len().min(self.0.room - state.0.len());
        state.0.extend(bytes.iter().take(count));
        self.0.changed.notify_all();
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for In {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let state = self.0.state.lock().unwrap();
        let empty = |state: &mut (VecDeque<u8>, bool)| state.1 && state.0.is_empty();
        let mut state = self.0.changed.wait_while(state, empty).unwrap();
        let count = state.0.read(bytes)?;
        self.0.changed.notify_all();
        Ok(count)
    }
}

// ---- Objects.

/// Answers with the request.
pub const ECHO: u32 = 1;
/// A new [`Thing`].
pub const NEW: u32 = 2;
pub const PANIC: u32 = 3;
/// Until it is cancelled, whose reason is the error it answers with.
pub const HANG: u32 = 4;
/// Keeps the first reference.
pub const KEEP: u32 = 5;
/// From its future: starts an `ECHO` of the caller, with a reference.
pub const BACK: u32 = 6;
/// From inside the call: calls the caller, which is not allowed.
pub const CALL_INSIDE: u32 = 7;
/// From inside the call: a `LOG` of the caller.
pub const NOTIFY_BACK: u32 = 8;
pub const LOG: u32 = 9;
pub const PANIC_LATER: u32 = 10;
/// Until [`State::open_gate`]. Its future has the references until it ends.
pub const GATE: u32 = 11;
/// Closes the connection in [`State::connection`].
pub const CLOSE: u32 = 12;
/// An object that panics when it is dropped.
pub const PANICKY: u32 = 13;
/// From its future: calls `ECHO` of the caller, and waits for it right there.
pub const CALL_BACK: u32 = 14;
/// So many zeroes as the request says.
pub const ZEROES: u32 = 15;
/// What a thread wrote before it woke the future.
pub const WRITTEN: u32 = 16;

/// What a test and the objects of one side share.
#[derive(Default)]
pub struct State {
    things: AtomicUsize,
    pub log: Mutex<Vec<String>>,
    pub kept: Mutex<Vec<Remote>>,
    pub connection: Mutex<Option<Connection>>,
    /// How many [`HANG`]s have been polled.
    pub hangs: AtomicUsize,
    /// How many [`PANICKY`] objects were dropped.
    pub panics: AtomicUsize,
    peer: Mutex<Option<Peer>>,
    /// Whether it is open, and the last waker of each future that waits.
    gate: Mutex<(bool, Vec<Waker>)>,
}

impl State {
    pub fn things(&self) -> usize {
        self.things.load(SeqCst)
    }
    /// The other side, once it has called.
    pub fn peer(&self) -> Peer {
        eventually("a first call", || self.peer.lock().unwrap().is_some());
        self.peer.lock().unwrap().unwrap()
    }
    /// How many futures have been polled at the closed gate.
    pub fn at_gate(&self) -> usize {
        self.gate.lock().unwrap().1.len()
    }
    pub fn open_gate(&self) {
        let waiting = {
            let mut gate = self.gate.lock().unwrap();
            gate.0 = true;
            std::mem::take(&mut gate.1)
        };
        waiting.into_iter().for_each(Waker::wake);
    }
    /// One reference to a new thing.
    pub fn refs(self: &Arc<Self>) -> Refs {
        Refs::from([Ref::Local(Thing::new(self))])
    }
}

pub struct Thing(Arc<State>);

impl Thing {
    pub fn new(state: &Arc<State>) -> Arc<Self> {
        state.things.fetch_add(1, SeqCst);
        Arc::new(Self(state.clone()))
    }
}

impl Drop for Thing {
    fn drop(&mut self) {
        self.0.things.fetch_sub(1, SeqCst);
    }
}

struct Panicky(Arc<State>);
impl Object for Panicky {}
impl Drop for Panicky {
    fn drop(&mut self) {
        self.0.panics.fetch_add(1, SeqCst);
        panic!("in a drop");
    }
}

#[derive(Default)]
struct Cell(UnsafeCell<[u8; 7]>);
// SAFETY: `WRITTEN` writes it before a wake and reads it after that.
unsafe impl Sync for Cell {}

impl Object for Thing {
    fn call(&self, op: u32, request: Request<'_>, peer: Peer) -> Outcome {
        self.0.peer.lock().unwrap().get_or_insert(peer);
        match op {
            ECHO => Ok(Message::new(request.data.to_vec(), request.refs)),
            NEW => Ok(Message::new(vec![], self.0.refs())),
            PANICKY => {
                let object = Arc::new(Panicky(self.0.clone()));
                Ok(Message::new(vec![], [Ref::Local(object)]))
            }
            PANIC => panic!("in a call"),
            KEEP => {
                let mut refs = request.refs;
                let kept = refs.take_remote(0).unwrap();
                self.0.kept.lock().unwrap().push(kept);
                Ok(Message::default())
            }
            CALL_INSIDE => peer
                .call(ECHO, &[], Refs::none())
                .map_err(|_| Refusal::NoSuchOp),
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
            ZEROES => {
                let count = usize::from_le_bytes(request.data.try_into().unwrap());
                Ok(Message::new(vec![0; count], self.0.refs()))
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
                let (cancel, state) = (cx.cancel(), self.0.clone());
                Started::future(async move {
                    state.hangs.fetch_add(1, SeqCst);
                    let why = cancel.cancelled().await;
                    Err(Refusal::Error(why.to_vec().into()))
                })
            }
            BACK => Started::future(async move {
                peer.start(ECHO, &data, self.0.refs())
                    .await
                    .map_err(|_| Refusal::NoSuchOp)
            }),
            CALL_BACK => Started::future(async move {
                peer.call(ECHO, &data, self.0.refs())
                    .map_err(|_| Refusal::NoSuchOp)
            }),
            GATE => {
                let mut place = None;
                let held = request.refs;
                Started::future(std::future::poll_fn(move |cx| {
                    let _held = &held;
                    let mut gate = self.0.gate.lock().unwrap();
                    if gate.0 {
                        return Poll::Ready(Ok(data.clone().into()));
                    }
                    let waker = cx.waker().clone();
                    match place.and_then(|place: usize| gate.1.get_mut(place)) {
                        Some(old) => *old = waker,
                        None => {
                            place = Some(gate.1.len());
                            gate.1.push(waker);
                        }
                    }
                    Poll::Pending
                }))
            }
            WRITTEN => {
                let mut cell = None;
                Started::future(std::future::poll_fn(move |cx| {
                    let Some(cell) = &cell else {
                        let (new, waker) = (Arc::<Cell>::default(), cx.waker().clone());
                        cell = Some(new.clone());
                        thread::spawn(move || {
                            // SAFETY: nobody reads before the wake.
                            unsafe { *new.0.get() = *b"written" };
                            waker.wake();
                        });
                        return Poll::Pending;
                    };
                    // SAFETY: nobody polls without a wake, and this is the
                    // second poll.
                    Poll::Ready(Ok(unsafe { *cell.0.get() }.to_vec().into()))
                }))
            }
            PANIC_LATER => Started::future(async { panic!("in a poll") }),
            _ => Started::Ready(self.call(op, request, peer)),
        }
    }
}

pub fn error(text: &str) -> Vec<u8> {
    format!("error: {text}").into()
}

/// The states of plugins, by hello: `accept` has nothing else to find one with.
static STATES: LazyLock<Mutex<HashMap<u64, Arc<State>>>> = LazyLock::new(Mutex::default);

pub struct ThingPlugin;
impl Plugin for ThingPlugin {
    fn accept(hello: &[u8], link: Link, _: PortFns) -> Answer {
        let state = <[u8; 8]>::try_from(hello)
            .ok()
            .and_then(|key| STATES.lock().unwrap().remove(&u64::from_le_bytes(key)))
            .expect("a hello of this test");
        Answer {
            hello: format!("{link:?}").into(),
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

/// The hello that finds a plugin's state.
pub fn hello(state: &Arc<State>) -> [u8; 8] {
    static KEY: AtomicU64 = AtomicU64::new(0);
    let key = KEY.fetch_add(1, SeqCst);
    STATES.lock().unwrap().insert(key, state.clone());
    key.to_le_bytes()
}

// ---- Pairs.

/// A connection with a [`Thing`] at each end.
pub struct Pair {
    pub connection: Connection,
    pub host: Arc<State>,
    pub plugin: Arc<State>,
    pub threads: Threads,
}

/// Both ends' threads, if the link has any.
pub struct Threads(Option<(Running, JoinHandle<Ended>)>);

/// Over the native link, which has no threads of its own.
pub fn native() -> Pair {
    let (host, plugin) = (Arc::new(State::default()), Arc::new(State::default()));
    let entry = Entry::of::<ThingPlugin>();
    let connected = entry
        .connect(&hello(&plugin), Thing::new(&host), error)
        .expect("connected");
    assert_eq!(
        connected.hello[..],
        *format!("{:?}", entry.link()).as_bytes()
    );
    Pair {
        connection: connected.connection,
        host,
        plugin,
        threads: Threads(None),
    }
}

/// Over streams. `room` is that of each.
pub fn pair(room: usize) -> Pair {
    let (host, plugin) = (Arc::new(State::default()), Arc::new(State::default()));
    let (to_plugin, from_host) = stream(room);
    let (to_host, from_plugin) = stream(room);
    let served = thread::spawn(move || serve::<ThingPlugin>(from_host, to_host));
    let root = Thing::new(&host);
    let (connected, running) =
        connect(from_plugin, to_plugin, &hello(&plugin), root, error).expect("connected");
    assert_eq!(&connected.hello[..], b"Pipe");
    Pair {
        connection: connected.connection,
        host,
        plugin,
        threads: Threads(Some((running, served))),
    }
}

impl Threads {
    /// Waits for both ends of a closed connection. Nothing of it runs then.
    pub fn join(self) {
        if let Some((running, served)) = self.0 {
            assert_eq!(running.join(), Ended::Closed);
            assert_eq!(served.join().expect("served"), Ended::Closed);
        }
    }
}

impl Pair {
    /// Closes it. Nothing is left alive or running.
    pub fn close(self) {
        self.connection.close();
        self.threads.join();
        assert_eq!((self.host.things(), self.plugin.things()), (0, 0));
    }

    /// Waits until each side has nothing but its root.
    pub fn settle(&self) {
        eventually("the end of every reference", || {
            (self.host.things(), self.plugin.things()) == (1, 1)
        });
        assert_eq!(self.connection.live_objects(), 0);
    }
}

// ---- Futures.

pub struct Count(thread::Thread, AtomicUsize);
impl Count {
    pub fn get(&self) -> usize {
        self.1.load(SeqCst)
    }
}
impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.1.fetch_add(1, SeqCst);
        self.0.unpark();
    }
}

/// A waker that counts its wakes.
pub fn counter() -> (Arc<Count>, Waker) {
    let count = Arc::new(Count(thread::current(), AtomicUsize::new(0)));
    (count.clone(), Waker::from(count))
}

pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let (_, waker) = counter();
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
            return out;
        }
        thread::park();
    }
}

pub fn poll_once(future: &mut ReplyFuture, waker: &Waker) -> Poll<Result<Message, Failure>> {
    Pin::new(future).poll(&mut Context::from_waker(waker))
}

#[track_caller]
pub fn new_thing(peer: Peer) -> Remote {
    let mut reply = peer.call(NEW, &[], Refs::none()).expect("a thing");
    reply.refs.take_remote(0).expect("a reference")
}

pub fn is_gone<T>(got: &Result<T, Failure>) -> bool {
    matches!(got, Err(Failure::Gone))
}

/// The text of an `Error`.
#[track_caller]
pub fn text(failure: Result<Message, Failure>) -> String {
    match failure {
        Err(Failure::Error(message)) => String::from_utf8_lossy(&message.data).into_owned(),
        other => panic!("not an error: {other:?}"),
    }
}
