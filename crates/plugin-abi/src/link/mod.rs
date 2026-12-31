//! The two sides of a plugin connection, without `unsafe`. Nothing here depends
//! on what carries the connection. The native link (`plugin-link-native`, over
//! [`capi`](crate::capi)) gives the layer above exactly this.
//!
//! What crosses is bytes, op numbers and object references. The protocol, one
//! layer up, gives them their meaning.
//!
//! # Using a connection
//!
//! heph connects and gets a [`Connected`]: the plugin's hello, and the
//! [`Connection`], whose drop closes it. A plugin implements [`Plugin`]: it reads
//! heph's hello and answers with its own and with its root object, or refuses.
//! Each side serves [`Object`]s and calls the other's through a [`Peer`] (the
//! other side's root object) and through [`Remote`]s (every other object of it).
//!
//! | To | Use |
//! |---|---|
//! | run an op that waits | [`Remote::start`] or [`Peer::start`], a future |
//! | run an op the other side answers from memory | [`Remote::call`], [`Peer::call`] |
//! | send a one-way op | [`Remote::notify`], [`Peer::notify`]. Nothing comes back, not even a failure |
//! | stop a running op | [`ReplyFuture::cancel`], then await it; or drop it |
//! | learn that the caller wants to stop | [`Start::cancel`] |
//! | give the other side an object | [`Ref::Local`] in a message's [`Refs`] |
//! | give one of its own back | [`Ref::Remote`] |
//! | end a reference | drop the [`Remote`] |
//! | close | drop the [`Connection`], or [`Connection::close`] |
//!
//! ```
//! use plugin_abi::link::*;
//! use std::sync::Arc;
//!
//! const GREETER: u32 = 1; // plugin → a new greeter
//! const GREET: u32 = 2; // greeter → a greeting
//!
//! struct Root;
//! impl Object for Root {
//!     fn start(self: Arc<Self>, op: u32, _: Request<'_>, _: &Start) -> Started {
//!         match op {
//!             GREETER => Started::Ready(Ok(Message::new(vec![], [Ref::Local(Arc::new(Greeter))]))),
//!             _ => Refusal::NoSuchOp.into(),
//!         }
//!     }
//! }
//!
//! struct Greeter;
//! impl Object for Greeter {
//!     fn start(self: Arc<Self>, op: u32, request: Request<'_>, _: &Start) -> Started {
//!         // The request is borrowed: copy what the future keeps.
//!         let name = request.data.to_vec();
//!         match op {
//!             GREET => Started::future(async move { Ok([b"hello ", &name[..]].concat().into()) }),
//!             _ => Refusal::NoSuchOp.into(),
//!         }
//!     }
//! }
//!
//! struct Hello;
//! impl Plugin for Hello {
//!     fn accept(_hello: &[u8], _link: Link, _functions: PortFns) -> Answer {
//!         Answer { hello: b"plugin's hello".to_vec(), root: Some(Arc::new(Root)) }
//!     }
//!     fn refuse(why: &str) -> Vec<u8> { why.into() }
//!     fn error(text: &str) -> Vec<u8> { text.into() }
//! }
//!
//! struct Heph;
//! impl Object for Heph {}
//!
//! # fn block_on<F: Future>(f: F) -> F::Output {
//! #     let mut f = std::pin::pin!(f);
//! #     let cx = &mut std::task::Context::from_waker(std::task::Waker::noop());
//! #     loop { if let std::task::Poll::Ready(r) = f.as_mut().poll(cx) { return r } }
//! # }
//! # block_on(async {
//! let entry = plugin_abi::capi::Entry::of::<Hello>();
//! let Connected { connection, hello } =
//!     entry.connect(b"heph's hello", Arc::new(Heph), |text| text.into())?;
//! assert_eq!(&hello[..], b"plugin's hello");
//! let mut reply = connection.peer().start(GREETER, &[], Refs::none()).await?;
//! let greeter = reply.refs.take_remote(0)?;
//! let greeting = greeter.start(GREET, b"you", Refs::none()).await?;
//! assert_eq!(&greeting.data[..], b"hello you");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! # }).unwrap();
//! ```
//!
//! # What the layer above has to keep to
//!
//! The types uphold the header's rules, except for these.
//!
//! - **What may be used from where.** Two places are limited: an object's `call`
//!   or `start`, and code that runs because the other side drops, cancels or
//!   wakes something of this side. There, only one-way ops
//!   ([`notify`](Peer::notify)), drops and wakers may be used on the connection.
//!   A future's `poll` may use everything, and so may a thread of one's own. A
//!   `call` or `start`, or the poll or cancel of a [`ReplyFuture`], from the
//!   wrong place panics, which fails the op that is served there.
//! - **Nothing waits** in any of them: not for another thread, a process or the
//!   network. A future returns `Pending` and is woken.
//! - **No runtime.** A future of one side is polled by the other, on any thread.
//! - **`call` or `start`** is a property of the op, and both sides know it. A
//!   one-way op arrives at [`Object::call`], where its reply is thrown away.
//! - **A plugin's first use** of heph comes after heph's first call. That is why
//!   an object gets its [`Peer`] with a call and [`Plugin::accept`] gets none.
//!   From then on the plugin may keep and copy it.
//!
//! # References
//!
//! [`Refs`] is what travels beside the payload, and the payload names an entry
//! by position. A received entry that nobody took is ended when the message is
//! dropped, so a message can be refused at any point and leaks nothing.
//! [`Refs::take`] gives an entry once, and `None` for a position that is past the
//! end or was taken before.
//!
//! A [`Ref::Local`] of a received message is an object of one's own that came
//! back; upcast it to `Arc<dyn Any + Send + Sync>` to find out which.
//!
//! A [`Remote`] cannot be given back while it is used, since giving it moves it
//! (a started future keeps the object alive by itself and does not count):
//!
//! ```compile_fail,E0505
//! # use plugin_abi::link::*;
//! fn wrong(remote: Remote) {
//!     let _ = remote.call(1, &[], Refs::from([Ref::Remote(remote)]));
//! }
//! ```
//!
//! # Failures
//!
//! [`Failure`] has one case for each status. A served object answers with a
//! message or a [`Refusal`]; `HEPH_GONE` and `HEPH_BAD_OBJECT` are the link's to
//! give. A panic in anything served becomes `HEPH_ERR` with the bytes that the
//! side's `error` function makes of its text.
//!
//! # Close
//!
//! [`Connection::close`] stops new calls at once: [`Failure::Gone`]. The plugin
//! learns of it when the last call returned and the last [`ReplyFuture`] is
//! dropped or answered, so cancel or drop those first. Then the objects of both
//! sides that only the connection held are dropped. Futures of heph that the
//! plugin still polls answer [`Failure::Gone`], and are woken if they wait.
//!
//! A connection leaves about 4 KiB behind on each side: the other side may hold
//! the pointer to it until the process exits.

mod entry;
mod future;
mod gate;
mod one_copy;
pub mod relay;
mod table;
#[cfg(test)]
mod tests;
pub mod wire;

pub use crate::capi::{PortFn, PortFns};
pub use entry::{KNOWN, Known, NoEntry, pick};
pub use future::{Cancel, Cancelled, ReplyFuture, ServedFuture, Started};
pub use one_copy::one_copy;
#[cfg(feature = "test-support")]
pub use one_copy::set_one_copy;
pub use wire::Conn;

use std::any::Any;
use std::cell::{OnceCell, RefCell};
use std::ops::Deref;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use wire::{Status, Use};

/// Something the other side can call.
pub trait Object: Any + Send + Sync {
    /// An op that completes without waiting, one-way ops included.
    fn call(&self, op: u32, request: Request<'_>, peer: Peer) -> Outcome {
        let _ = (op, request, peer);
        Err(Refusal::NoSuchOp)
    }

    /// An op that may wait. It must not wait here, only in the future it returns.
    fn start(self: Arc<Self>, op: u32, request: Request<'_>, cx: &Start) -> Started {
        let _ = (op, request, cx);
        Refusal::NoSuchOp.into()
    }
}

/// What an object answers.
pub type Outcome = Result<Message, Refusal>;

/// Why an object did not do what was asked.
#[derive(Debug)]
pub enum Refusal {
    /// The protocol's `Error` message.
    Error(Message),
    /// The object has no such op. The caller never asks for an op of a feature
    /// that is off, so this is a bug on one of the sides.
    NoSuchOp,
}

/// A request as an object sees it. The payload is the caller's memory.
#[derive(Debug)]
pub struct Request<'a> {
    pub data: &'a [u8],
    pub refs: Refs,
}

/// What an object's [`start`](Object::start) may keep for its future.
#[derive(Debug)]
pub struct Start {
    peer: Peer,
    cancel: OnceCell<Cancel>,
}

impl Start {
    pub fn peer(&self) -> Peer {
        self.peer
    }

    /// The caller's wish to stop. A future that never asks for it runs until it
    /// is done or dropped.
    pub fn cancel(&self) -> Cancel {
        self.cancel.get_or_init(Cancel::default).clone()
    }
}

/// A payload with the references it names.
#[derive(Debug, Default)]
pub struct Message {
    pub data: Payload,
    pub refs: Refs,
}

impl Message {
    pub fn new(data: impl Into<Payload>, refs: impl Into<Refs>) -> Self {
        Self {
            data: data.into(),
            refs: refs.into(),
        }
    }
}

impl<T: Into<Payload>> From<T> for Message {
    fn from(data: T) -> Self {
        Self::new(data, Refs::none())
    }
}

/// Bytes, wherever they are: one's own, or a reply still in the other side's
/// memory, which is freed there when this is dropped. That may happen at any
/// time, also after the connection closed.
#[derive(Debug)]
pub struct Payload(Bytes);

#[derive(Debug)]
enum Bytes {
    Owned(Vec<u8>),
    Static(&'static [u8]),
    Foreign(crate::capi::ForeignMsg),
}

impl Deref for Payload {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match &self.0 {
            Bytes::Owned(data) => data,
            Bytes::Static(data) => data,
            Bytes::Foreign(message) => message.data(),
        }
    }
}

impl AsRef<[u8]> for Payload {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl Default for Payload {
    fn default() -> Self {
        Self(Bytes::Static(&[]))
    }
}

impl From<Vec<u8>> for Payload {
    fn from(data: Vec<u8>) -> Self {
        Self(Bytes::Owned(data))
    }
}

impl From<&'static [u8]> for Payload {
    fn from(data: &'static [u8]) -> Self {
        Self(Bytes::Static(data))
    }
}

impl From<crate::capi::ForeignMsg> for Payload {
    fn from(message: crate::capi::ForeignMsg) -> Self {
        Self(Bytes::Foreign(message))
    }
}

/// One reference in a message.
pub enum Ref {
    /// An object of this side. Sending it lets the other side call it until it
    /// ends the reference; receiving it means that such a reference came back.
    Local(Arc<dyn Object>),
    /// An object of the other side. Sending it gives it back.
    Remote(Remote),
}

impl std::fmt::Debug for Ref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(_) => f.write_str("Local"),
            Self::Remote(remote) => remote.fmt(f),
        }
    }
}

/// The references of a message, by position.
#[derive(Debug, Default)]
pub struct Refs(Vec<Option<Ref>>);

impl Refs {
    pub const fn none() -> Self {
        Self(Vec::new())
    }

    /// How many the message came with, taken ones included.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Adds one, and says at which position.
    pub fn push(&mut self, entry: Ref) -> u32 {
        self.0.push(Some(entry));
        u32::try_from(self.0.len() - 1).unwrap_or(u32::MAX)
    }

    /// The entry at `position`, once.
    pub fn take(&mut self, position: u32) -> Option<Ref> {
        self.0.get_mut(usize::try_from(position).ok()?)?.take()
    }

    /// Those at `positions`, in this order. The others are ended. One that is not
    /// there keeps its place, and the message cannot be sent.
    pub(crate) fn arrange(mut self, positions: &[usize]) -> Self {
        let mut take = |at: &usize| self.0.get_mut(*at).and_then(Option::take);
        Self(positions.iter().map(&mut take).collect())
    }

    /// [`take`](Self::take), for a position that has to hold an object of the
    /// other side.
    pub fn take_remote(&mut self, position: u32) -> Result<Remote, NoSuchRef> {
        match self.take(position) {
            Some(Ref::Remote(remote)) => Ok(remote),
            Some(Ref::Local(_)) | None => Err(NoSuchRef { position }),
        }
    }

    /// [`take`](Self::take), for a position that has to hold an object of this
    /// side.
    pub fn take_local(&mut self, position: u32) -> Result<Arc<dyn Object>, NoSuchRef> {
        match self.take(position) {
            Some(Ref::Local(object)) => Ok(object),
            Some(Ref::Remote(_)) | None => Err(NoSuchRef { position }),
        }
    }
}

impl<const N: usize> From<[Ref; N]> for Refs {
    fn from(refs: [Ref; N]) -> Self {
        refs.into_iter().collect()
    }
}

impl FromIterator<Ref> for Refs {
    fn from_iter<T: IntoIterator<Item = Ref>>(refs: T) -> Self {
        Self(refs.into_iter().map(Some).collect())
    }
}

/// A message names a reference that it does not have, has used already, or that
/// is an object of the other kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoSuchRef {
    pub position: u32,
}

impl std::fmt::Display for NoSuchRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the message has no usable reference {}", self.position)
    }
}

impl std::error::Error for NoSuchRef {}

/// Why a call has no reply.
#[derive(Debug)]
pub enum Failure {
    /// The protocol's `Error` message.
    Error(Message),
    /// The other side's object does not know the op: a bug on one of the sides.
    NoSuchOp,
    /// The other side has no such object: a bug, too.
    BadObject,
    /// The connection is closed, or the other side is dead.
    Gone,
    /// A status that was added later.
    Unknown(i32),
    /// Not sent: a reference in it belongs to another connection, or was taken
    /// out before.
    BadRef,
    /// The reply breaks the link's rules.
    Broken(&'static str),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Error(_) => write!(f, "the other side answered with an error"),
            Self::NoSuchOp => write!(f, "the other side does not know this op"),
            Self::BadObject => write!(f, "the other side does not know this object"),
            Self::Gone => write!(f, "the plugin connection is closed"),
            Self::Unknown(status) => write!(f, "the other side answered with status {status}"),
            Self::BadRef => write!(
                f,
                "not sent: a reference belongs to another plugin connection, or is missing"
            ),
            Self::Broken(why) => write!(f, "the other side's reply is broken: {why}"),
        }
    }
}

impl std::error::Error for Failure {}

/// The other side's root object. A copy is the same one. Once the connection is
/// closed, every use of it is [`Failure::Gone`].
#[derive(Clone, Copy)]
pub struct Peer {
    conn: &'static Conn,
}

/// One reference to an object of the other side. Dropping it ends the reference.
pub struct Remote {
    conn: &'static Conn,
    /// Never 0: releasing that would close the connection. A function added to
    /// the port names an object by it.
    pub(crate) id: u64,
}

macro_rules! calls {
    ($id:expr) => {
        /// Runs an op that the other side answers from memory.
        pub fn call(&self, op: u32, data: &[u8], refs: Refs) -> Result<Message, Failure> {
            self.conn.call($id(self), op, data, refs)
        }

        /// Sends a one-way op. The caller never learns whether it arrived.
        pub fn notify(&self, op: u32, data: &[u8]) {
            self.conn.notify($id(self), op, data);
        }

        /// Begins an op. `data` is only borrowed for this call. The other side
        /// has the references at once, whether the future is polled or not.
        pub fn start(&self, op: u32, data: &[u8], refs: Refs) -> ReplyFuture {
            self.conn.start($id(self), op, data, refs)
        }
    };
}

impl Peer {
    calls!(|_: &Peer| 0);
}

impl Remote {
    calls!(|remote: &Remote| remote.id);

    /// The root object of the connection that this one is of.
    pub(crate) fn peer(&self) -> Peer {
        self.conn.peer()
    }

    /// Those of the port that this object is called through, for the check that [`PortFns`] describes.
    pub(crate) fn functions(&self) -> PortFns {
        self.conn.functions()
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.conn.release(self.id);
    }
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Peer")
    }
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Remote({})", self.id)
    }
}

/// What carries a connection. heph's hello depends on it: what the link cannot
/// carry is missing from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Link {
    /// The native link, over the C layer of this number.
    C { layer: u32 },
    /// Frames over a pipe. Nothing but messages crosses. heph has no such link:
    /// tests connect with it to cover what a link may lack.
    Pipe,
}

/// What the two sides of a link have in common, besides the messages.
///
/// It has no default: every link says each of these for itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shares {
    /// One file system: a path of one side is the same file for the other.
    pub files: bool,
    /// One process: its descriptors, its terminal, its children.
    pub process: bool,
}

impl Link {
    /// What a feature that needs more than messages can count on.
    #[must_use]
    pub fn shares(self) -> Shares {
        // No wildcard: whoever adds a link answers here.
        match self {
            Link::C { layer: _ } => Shares {
                files: true,
                process: true,
            },
            // The program at the other end may see other files, in a container or
            // on another machine.
            Link::Pipe => Shares {
                files: false,
                process: false,
            },
        }
    }
}

/// Makes the bytes of the protocol's `Error` out of a text. For failures that
/// happen below the protocol, such as a panic.
pub type ErrorEncoder = fn(&str) -> Vec<u8>;

/// A plugin, as a link sees it: what answers heph's hello.
pub trait Plugin: 'static {
    /// Opens one connection. It may be called any number of times, from any
    /// thread, at the same time. `functions` are those of heph's port, for the
    /// check that [`PortFns`] describes.
    fn accept(hello: &[u8], link: Link, functions: PortFns) -> Answer;

    /// The hello of a plugin that cannot even look at heph's: this heph breaks
    /// the link's rules, or [`accept`](Self::accept) panicked.
    fn refuse(why: &str) -> Vec<u8>;

    /// The plugin's [`ErrorEncoder`].
    fn error(text: &str) -> Vec<u8>;
}

/// What [`Plugin::accept`] answers.
pub struct Answer {
    /// The plugin's hello. heph gets it either way.
    pub hello: Vec<u8>,
    /// The plugin's root object, or `None` to refuse the connection.
    pub root: Option<Arc<dyn Object>>,
}

/// An open connection, as heph gets it.
#[derive(Debug)]
pub struct Connected {
    pub connection: Connection,
    /// The plugin's hello.
    pub hello: Payload,
}

/// Why there is no connection.
#[derive(Debug)]
pub enum ConnectError {
    /// The plugin said no. Its hello says why.
    Refused { hello: Payload },
    /// The plugin, or what connects to it, does not keep to the link's rules.
    Broken(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { .. } => write!(f, "the plugin refused the connection"),
            Self::Broken(why) => write!(f, "the plugin's side of the connection is broken: {why}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// heph's end of a connection. Dropping it closes the connection.
#[derive(Debug)]
pub struct Connection(Peer);

impl Connection {
    pub fn peer(&self) -> Peer {
        self.0
    }

    /// Those of the plugin's port, for the check that [`PortFns`] describes.
    pub fn functions(&self) -> PortFns {
        self.0.conn.functions()
    }

    /// See "Close" in the [module's docs](self).
    pub fn close(self) {}

    /// How many references to heph's objects the plugin holds.
    pub fn live_objects(&self) -> usize {
        self.0.conn.live_objects()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.conn.ask_to_close();
    }
}

/// What the other side of a connection called on this thread.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// A `poll`: everything may be used.
    Poll,
    /// Any other: nothing that has an answer.
    Short,
}

thread_local! {
    /// The calls that this thread is in, innermost last. A rule binds the connection
    /// that it was called on: a host that has a plugin of its own calls that one
    /// from inside a call of heph.
    ///
    /// A thread that ends may still drop things after this. It checks nothing then.
    static SCOPES: RefCell<Vec<(*const Conn, Scope)>> = const { RefCell::new(Vec::new()) };
}

pub(crate) struct Entered(());

impl Scope {
    pub(crate) fn enter(self, conn: &Conn) -> Entered {
        let _ended = SCOPES.try_with(|scopes| scopes.borrow_mut().push((conn, self)));
        Entered(())
    }

    fn of(conn: &Conn) -> Option<Self> {
        let find = |scopes: &RefCell<Vec<(*const Conn, Self)>>| {
            let scopes = scopes.borrow();
            let mut innermost = scopes.iter().rev();
            let on_it = innermost.find(|(of, _)| std::ptr::eq(*of, conn));
            on_it.map(|(_, scope)| *scope)
        };
        SCOPES.try_with(find).ok().flatten()
    }

    /// Panics where the rules allow no `call`, `start`, `poll` or `cancel`, so the
    /// op that is served there fails. One that fails already is let through: a
    /// second panic would end the process.
    fn assert_may_call(conn: &Conn) {
        assert!(
            Self::of(conn) != Some(Self::Short) || std::thread::panicking(),
            "the other side of a plugin connection was called from inside a `call`, a `start`, \
             a `cancel`, a drop or a waker that it runs itself, where only one-way ops may be \
             sent: hand the work over first, then call. Put it into the future that answers the \
             op, or on a task or thread of your own"
        );
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        let _ended = SCOPES.try_with(|scopes| scopes.borrow_mut().pop());
    }
}

/// Runs what must not unwind into the other side. A panic comes back as text.
pub(crate) fn guarded<R>(f: impl FnOnce() -> R) -> Result<R, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|panic| {
        let text = panic
            .downcast_ref::<&str>()
            .map(|text| (*text).to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic without a text".to_string());
        // Whoever panics with a value whose drop panics, too, has it leaked.
        if let Err(again) = catch_unwind(AssertUnwindSafe(|| drop(panic))) {
            Box::leak(again);
        }
        text
    })
}

/// How many parts the tables and the gate have.
const SHARDS: usize = 16;

/// On a cache line of its own, and out of reach of its neighbour's prefetch.
#[repr(align(128))]
struct Padded<T>(T);

/// The part this thread uses where it has a choice.
fn home_shard() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static HOME: usize = NEXT.fetch_add(1, Ordering::Relaxed) % SHARDS;
    }
    HOME.with(|home| *home)
}
