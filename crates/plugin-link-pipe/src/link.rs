//! A connection over two streams of [frames](crate::frame).
//!
//! Each end has these threads, and all of them end with the connection:
//!
//! - **The reader** takes one frame after the other and serves calls, starts and
//!   releases right there, which keeps their order. It never polls a future and
//!   never waits for one.
//! - **The writer** has a queue without a limit, so nobody who sends something
//!   waits for the other side to read.
//! - **The pollers** run the futures this end serves. There are a few, since a
//!   `poll` may block in a call to the other side. That call is answered by the
//!   other side's reader, so it ends whatever the pollers do.
//!
//! One lock holds everything they share. Nothing foreign runs under it: no
//! object, no future, no waker, no drop of one, and no free of a payload.

mod port;
mod run;

use crate::frame::{self, Frame, GIVEN_BACK, Limits, ReadError, Reply};
use plugin_abi::link::wire::{Conn, End, RawReply, ServedFuture, Status};
use plugin_abi::link::{
    Answer, ConnectError, Connected, ErrorEncoder, Link, Object, Payload, Plugin, PortFns,
};
use port::Port;
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufReader, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::Waker;
use std::thread::{self, JoinHandle, ThreadId};

const POLLERS: usize = 4;

/// Why a connection is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// heph closed it.
    Closed,
    /// The other side's stream ended without a close: it died.
    Died,
    /// The other side broke the rules of the frames, or its stream failed.
    Broken(String),
    /// There was none: the plugin refused it. Only [`serve`] says so.
    Refused,
}

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => write!(f, "the plugin connection was closed"),
            Self::Died => write!(f, "the other side of the plugin connection is gone"),
            Self::Broken(why) => write!(f, "the plugin connection is broken: {why}"),
            Self::Refused => write!(f, "the plugin refused the connection"),
        }
    }
}

impl From<ReadError> for Ended {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::End => Self::Died,
            ReadError::Malformed(why) => Self::Broken(why),
            error @ ReadError::Io(_) => Self::Broken(error.to_string()),
        }
    }
}

/// The threads of heph's end. Dropping it leaves them to end by themselves.
#[derive(Debug)]
pub struct Running {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Running {
    /// Why the connection is over, or `None` while it is not. After a close it
    /// is over once the plugin has ended its stream, too.
    pub fn ended(&self) -> Option<Ended> {
        self.shared.lock().ended.clone()
    }

    /// Waits until the connection is over and nothing of it runs any more. That
    /// takes a close or the end of the other side, and there is no time limit:
    /// whoever started the program ends it.
    pub fn join(self) -> Ended {
        join(&self.shared, self.threads)
    }
}

/// Opens a connection to the plugin that reads what is written `to` it and
/// writes what comes `from` it. `root` is the object 0 that the plugin calls, and
/// `error` makes the protocol's `Error` out of a text.
///
/// It waits for the plugin's answer without a time limit. Whoever started the
/// program has one, and ends the program: then its stream ends, and so does this.
pub fn connect(
    from: impl Read + Send + 'static,
    to: impl Write + Send + 'static,
    hello: &[u8],
    root: Arc<dyn Object>,
    error: ErrorEncoder,
) -> Result<(Connected, Running), ConnectError> {
    let broken = |why: &str| Err(ConnectError::Broken(why.to_string()));
    let shared = Shared::new(Conn::open(End::Heph, root, error));
    if hello.len() > shared.limits.hello {
        shared.end(Ended::Closed);
        return broken("heph's hello is longer than a frame may be");
    }
    let mut from = BufReader::new(from);
    shared.send(Frame::Hello(hello.to_vec().into()));
    // Not from here: a program that prints a lot before it reads would wait for
    // this side to read, and this side for it.
    let mut threads = match shared.spawn_writer(to) {
        Ok(writer) => vec![writer],
        Err(error) => {
            shared.end(Ended::Closed);
            return broken(&format!("starting a thread: {error}"));
        }
    };
    let failed = match frame::read(&mut from, &shared.limits) {
        Ok(Frame::Accept(hello)) => {
            shared.conn.set_transport(Port(shared.clone()));
            let reader = shared.clone();
            let spawned = shared.spawn_pollers(&mut threads).and_then(|()| {
                threads.push(spawn("read", move || {
                    let ended = reader.read(from);
                    reader.end(ended);
                })?);
                Ok(())
            });
            match spawned {
                Ok(()) => {
                    let connected = Connected {
                        connection: shared.conn.connection(),
                        hello: hello.into(),
                    };
                    return Ok((connected, Running { shared, threads }));
                }
                Err(error) => ConnectError::Broken(format!("starting a thread: {error}")),
            }
        }
        Ok(Frame::Refuse(hello)) => ConnectError::Refused {
            hello: hello.into(),
        },
        Ok(other) => ConnectError::Broken(format!("its first frame is a {} frame", other.name())),
        Err(ReadError::End) => ConnectError::Broken("it ended before it answered".to_string()),
        Err(error) => ConnectError::Broken(error.to_string()),
    };
    // The writer is not joined: it may be stuck in a hello that nobody reads,
    // until the program ends.
    shared.end(Ended::Closed);
    Err(failed)
}

/// Serves the plugin `P` to the heph behind the two streams, and returns once
/// the connection is over and nothing of it runs any more.
///
/// A program must not write anything else to the stream `to`.
pub fn serve<P: Plugin>(from: impl Read, mut to: impl Write + Send + 'static) -> Ended {
    let limits = Limits::default();
    let mut from = BufReader::new(from);
    let hello = match frame::read(&mut from, &limits) {
        Ok(Frame::Hello(hello)) => hello,
        Ok(other) => return Ended::Broken(format!("its first frame is a {} frame", other.name())),
        Err(error) => return error.into(),
    };
    let refuse = |why: &str| {
        // One that panics, or says too much, leaves the refusal without words.
        let mut hello = guarded(|| P::refuse(why)).unwrap_or_default();
        if hello.len() > limits.hello {
            hello = Vec::new();
        }
        (hello, None)
    };
    // Nothing but messages crosses a pipe, so heph's port has no functions here.
    let accept = || P::accept(&hello, Link::Pipe, PortFns::default());
    let (hello, root) = match guarded(accept) {
        Ok(Answer { hello, .. }) if hello.len() > limits.hello => {
            refuse("the plugin's hello is longer than a frame may be")
        }
        Ok(Answer { hello, root }) => (hello, root),
        Err(panic) => refuse(&format!(
            "the plugin panicked while it was connecting: {panic}"
        )),
    };
    let Some(root) = root else {
        return match write(&mut to, &Frame::Refuse(hello)).and_then(|()| to.flush()) {
            Ok(()) => Ended::Refused,
            Err(_) => Ended::Died,
        };
    };
    let shared = Shared::new(Conn::open(End::Plugin, root, P::error));
    shared.conn.set_transport(Port(shared.clone()));
    shared.send(Frame::Accept(hello.into()));
    let mut threads = Vec::new();
    let spawned = shared
        .spawn_writer(to)
        .map(|writer| threads.push(writer))
        .and_then(|()| shared.spawn_pollers(&mut threads));
    let ended = match spawned {
        Ok(()) => shared.read(from),
        Err(error) => Ended::Broken(format!("starting a thread: {error}")),
    };
    shared.end(ended);
    join(&shared, threads)
}

fn join(shared: &Shared, threads: Vec<JoinHandle<()>>) -> Ended {
    let mut panicked = false;
    for thread in threads {
        panicked |= thread.join().is_err();
    }
    let ended = shared.lock().ended.clone();
    match ended {
        Some(ended) if !panicked => ended,
        _ => Ended::Broken("a thread of the link panicked".to_string()),
    }
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(format!("plugin-pipe-{name}"))
        .spawn(run)
}

fn write<D: std::ops::Deref<Target = [u8]>>(
    to: &mut impl Write,
    frame: &Frame<D>,
) -> io::Result<()> {
    to.write_all(&frame.head())?;
    to.write_all(frame.data())
}

/// Runs foreign code that must not end one of our threads. A panic comes back as
/// text.
fn guarded<R>(run: impl FnOnce() -> R) -> Result<R, String> {
    catch_unwind(AssertUnwindSafe(run)).map_err(|panic| {
        let text = panic
            .downcast_ref::<&str>()
            .map(|text| (*text).to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic without a text".to_string());
        // Its drop may panic, too.
        Box::leak(panic);
        text
    })
}

fn wake(waker: Option<Waker>) {
    if let Some(waker) = waker {
        // One that panics has had its wake.
        drop(guarded(|| waker.wake()));
    }
}

/// One end of a connection.
struct Shared {
    conn: &'static Conn,
    limits: Limits,
    state: Mutex<State>,
    /// A frame is in the queue, or the queue is sealed.
    to_write: Condvar,
    /// A task is runnable, or the pollers may be done.
    to_run: Condvar,
}

#[derive(Default)]
struct State {
    /// What the writer has not taken yet. Numbering a frame and queueing it is
    /// one step, so ids go out in their order.
    queue: VecDeque<Frame<Payload>>,
    /// Nothing is added to the queue any more: a `CLOSE` was, or the connection
    /// is over.
    sealed: bool,
    /// The other side does not take our frames any more. They are thrown away,
    /// and the end of its own stream says what became of it.
    deaf: bool,
    /// This side has sent a `CALL`, `NOTIFY` or `START`.
    asked: bool,
    /// The reader is serving a call of the other side.
    serving: bool,
    /// A close waits for the reply of that call.
    close_after: bool,
    /// The thread that reads, while it does.
    reader: Option<ThreadId>,
    last_id: u64,
    /// What this side asked, until it has its reply and the reply its owner.
    waiting: HashMap<u64, Wait>,
    /// The futures this side serves, until their replies are sent.
    tasks: HashMap<u64, Task>,
    runnable: VecDeque<u64>,
    ended: Option<Ended>,
}

/// A `CALL` or a `START` of this side.
#[derive(Default)]
struct Wait {
    waker: Option<Waker>,
    reply: Option<RawReply>,
    /// Nobody wants the reply. It comes all the same, and the references in it
    /// have to be ended.
    dropped: bool,
}

/// A future of this side, and what the other side has said about it since it
/// ran last. The reader only leaves a note, since a running `poll` may itself
/// wait for the reader.
struct Task {
    /// `None` while a poller has it.
    work: Option<Work>,
    cancels: Vec<Vec<u8>>,
    dropped: bool,
    /// To be run once more. An idle one is in `runnable` then.
    wanted: bool,
}

struct Work {
    future: ServedFuture,
    waker: Waker,
}

impl State {
    /// Queues a frame, or gives it back for the caller to drop outside the lock.
    fn push(&mut self, frame: Frame<Payload>) -> Result<(), Frame<Payload>> {
        if self.sealed || self.deaf {
            return Err(frame);
        }
        self.queue.push_back(frame);
        Ok(())
    }

    fn close(&mut self) {
        if !self.sealed {
            // A frame without a payload.
            drop(self.push(Frame::Close));
            self.sealed = true;
        }
    }
}

impl Shared {
    fn new(conn: &'static Conn) -> Arc<Self> {
        Arc::new(Self {
            conn,
            limits: Limits::default(),
            state: Mutex::default(),
            to_write: Condvar::new(),
            to_run: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing foreign runs under it, so it is whole.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, frame: Frame<Payload>) {
        let mut state = self.lock();
        let left = state.push(frame);
        drop(state);
        drop(left);
        self.to_write.notify_one();
    }

    /// Ends the references of a message that came for nobody.
    fn discard(&self, refs: impl IntoIterator<Item = u64>) {
        for entry in refs {
            match (entry & GIVEN_BACK, entry & !GIVEN_BACK) {
                (_, 0) => {}
                (0, obj) => self.send(Frame::Release { obj }),
                (_, own) => self.conn.serve_release(own),
            }
        }
    }

    /// Ends the references of a message of this side that is not sent. They had
    /// passed already, so this is what the other side would do.
    fn unsent(&self, refs: &[u64]) {
        self.discard(refs.iter().map(|entry| entry ^ GIVEN_BACK));
    }

    fn too_much(&self, data: &[u8], refs: &[u64]) -> bool {
        data.len() > self.limits.data || refs.len() > self.limits.refs
    }

    /// The end of the connection, whoever caused it. Every call still open is
    /// answered with `GONE`, every reference is void, every future is dropped.
    fn end(&self, ended: Ended) {
        let mut state = self.lock();
        if state.ended.is_some() {
            return;
        }
        // Once heph has closed, nothing else can happen to a connection.
        let closed = state.sealed;
        state.ended = Some(if closed { Ended::Closed } else { ended });
        state.sealed = true;
        state.reader = None;
        let queue = match closed {
            true => VecDeque::new(),
            false => std::mem::take(&mut state.queue),
        };
        let tasks: Vec<u64> = state.tasks.keys().copied().collect();
        for id in tasks {
            if let Some(task) = state.tasks.get_mut(&id) {
                task.dropped = true;
            }
            self.want(&mut state, id);
        }
        drop(state);
        self.to_write.notify_all();
        self.to_run.notify_all();
        drop(queue);
        // Before anyone is told, so that whoever learns of the end finds its
        // objects given back.
        self.conn.close();
        let mut wakers = Vec::new();
        self.lock().waiting.retain(|_, wait| {
            // A reply that came in time stays for its owner, who was woken then.
            wakers.extend(wait.waker.take());
            wait.reply.is_some()
        });
        for waker in wakers {
            wake(Some(waker));
        }
    }
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("ended", &self.lock().ended)
            .finish_non_exhaustive()
    }
}
