//! What a link is made of. Only links use this; everyone else uses the module
//! above.
//!
//! A link opens a [`Conn`], gives it a [`Transport`] to call the other side
//! with, and hands what the other side asks to `serve_call`, `serve_start` and
//! `serve_release`. The `Conn` does the rest: which objects the other side
//! holds, what the references of a message mean, when the connection may close,
//! and that no panic leaves it.

pub use super::future::ServedFuture;

use super::gate::{Gate, Slot};
use super::table::{Ended, Miss, Table};
use super::{
    ErrorEncoder, Failure, Message, Object, Outcome, Payload, Peer, PortFns, Ref, Refs, Refusal,
    Remote, ReplyFuture, Request, Scope, Start, guarded,
};
use crate::capi::raw;
use std::cell::OnceCell;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll};

/// In an id of a message's references: the object is the receiver's own, and
/// comes back.
const YOURS: u64 = 1 << 63;

/// How a call ended. The header's `HEPH_*` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status(pub i32);

impl Status {
    pub const OK: Self = Self(raw::HEPH_OK);
    pub const ERR: Self = Self(raw::HEPH_ERR);
    pub const NO_SUCH_OP: Self = Self(raw::HEPH_NO_SUCH_OP);
    pub const BAD_OBJECT: Self = Self(raw::HEPH_BAD_OBJECT);
    pub const GONE: Self = Self(raw::HEPH_GONE);

    /// Whether a reply comes with it.
    pub fn has_reply(self) -> bool {
        self == Self::OK || self == Self::ERR
    }
}

/// An answer as it crosses.
#[derive(Debug)]
pub struct RawReply {
    pub status: Status,
    pub data: Payload,
    pub objs: Vec<u64>,
    /// Set by a link that cannot even read the reply.
    pub broken: Option<&'static str>,
}

impl RawReply {
    pub fn status(status: Status) -> Self {
        Self::new(status, Payload::default(), Vec::new())
    }

    pub fn new(status: Status, data: Payload, objs: Vec<u64>) -> Self {
        Self {
            status,
            data,
            objs,
            broken: None,
        }
    }

    pub fn broken(why: &'static str) -> Self {
        Self {
            broken: Some(why),
            ..Self::status(Status::ERR)
        }
    }
}

/// How to call the other side. The ids in `objs` have passed to it once a method
/// is entered.
pub trait Transport: Send + Sync {
    /// Only the native link has a port that functions can be added to.
    fn functions(&self) -> PortFns {
        PortFns::default()
    }
    fn call(&self, obj: u64, op: u32, data: &[u8], objs: &[u64]) -> RawReply;
    /// Must not wait for the other side.
    fn notify(&self, obj: u64, op: u32, data: &[u8]);
    fn start(&self, obj: u64, op: u32, data: &[u8], objs: &[u64]) -> RawFuture;
    fn release(&self, obj: u64);
    /// heph's end only: tells the plugin that the connection is closed. Nothing
    /// is called after it.
    fn close(&self);
}

/// A future of the other side. Its drop abandons the op.
pub struct RawFuture(Raw);

enum Raw {
    Foreign(crate::capi::ForeignFuture),
    Link(Box<dyn LinkFuture>),
}

/// A future of a link other than the native one.
pub trait LinkFuture: Send {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<RawReply>;
    fn cancel(&mut self, why: &[u8]);
}

impl RawFuture {
    pub fn new(future: impl LinkFuture + 'static) -> Self {
        Self(Raw::Link(Box::new(future)))
    }

    /// `conn` is the connection that it came from.
    pub(super) fn poll(&mut self, cx: &mut Context<'_>, conn: &'static Conn) -> Poll<RawReply> {
        match &mut self.0 {
            Raw::Foreign(future) => future.poll(cx, conn),
            Raw::Link(future) => future.poll(cx),
        }
    }

    pub(super) fn cancel(&mut self, why: &[u8]) {
        match &mut self.0 {
            Raw::Foreign(future) => future.cancel(why),
            Raw::Link(future) => future.cancel(why),
        }
    }
}

impl From<crate::capi::ForeignFuture> for RawFuture {
    fn from(future: crate::capi::ForeignFuture) -> Self {
        Self(Raw::Foreign(future))
    }
}

/// Which end of the connection this is. Only heph closes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Heph,
    Plugin,
}

/// One end of one connection.
///
/// It is never freed: heph's must stay callable until the process exits
/// (rule "Threads, lifetime, failure"), and for the plugin's it means that a
/// thread of the plugin that is late cannot use freed memory. What it holds is
/// dropped at the close.
pub struct Conn {
    pub(super) table: Table,
    transport: OnceLock<Box<dyn Transport>>,
    /// heph's end: what must be over before the close.
    gate: Option<Gate>,
    encode: ErrorEncoder,
    end: End,
}

/// A use of the plugin's port, or, at the plugin's end, nothing.
pub(super) struct Use {
    pub(super) conn: &'static Conn,
    slot: Option<Slot>,
}

impl Drop for Use {
    fn drop(&mut self) {
        if let (Some(slot), Some(gate)) = (self.slot, &self.conn.gate)
            && gate.leave(slot)
        {
            self.conn.close();
        }
    }
}

// For links.
impl Conn {
    /// `root` is the object 0 that the other side calls.
    pub fn open(end: End, root: Arc<dyn Object>, encode: ErrorEncoder) -> &'static Self {
        // Reachable, so that a leak checker does not take them for leaks.
        static CONNS: Mutex<Vec<&'static Conn>> = Mutex::new(Vec::new());
        let conn: &'static Self = Box::leak(Box::new(Self {
            table: Table::new(root),
            transport: OnceLock::new(),
            gate: (end == End::Heph).then(Gate::new),
            encode,
            end,
        }));
        CONNS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(conn);
        conn
    }

    /// Until there is one, everything this side sends is [`Failure::Gone`]. The
    /// first one stays.
    pub fn set_transport(&self, transport: impl Transport + 'static) {
        self.transport.get_or_init(|| Box::new(transport));
    }

    pub fn end(&self) -> End {
        self.end
    }

    pub fn peer(&'static self) -> Peer {
        Peer { conn: self }
    }

    /// heph's handle, whose drop closes the connection.
    pub fn connection(&'static self) -> super::Connection {
        super::Connection(self.peer())
    }

    /// The other side calls. Never unwinds, and neither do the next two.
    pub fn serve_call(&'static self, obj: u64, op: u32, data: &[u8], objs: &[u64]) -> RawReply {
        let _scope = Scope::Short.enter(self);
        guarded(|| match self.admit(obj, objs) {
            Ok((object, refs)) => self.answer(object.call(op, Request { data, refs }, self.peer())),
            Err(status) => RawReply::status(status),
        })
        .unwrap_or_else(|panic| self.error(&panic))
    }

    /// The other side starts an op. A status means that the future is over
    /// before it began; it is what its first poll reports.
    pub fn serve_start(
        &'static self,
        obj: u64,
        op: u32,
        data: &[u8],
        objs: &[u64],
    ) -> Result<ServedFuture, Status> {
        let _scope = Scope::Short.enter(self);
        guarded(|| {
            let (object, refs) = self.admit(obj, objs)?;
            let cx = Start {
                peer: self.peer(),
                cancel: OnceCell::new(),
            };
            let started = object.start(op, Request { data, refs }, &cx);
            Ok(ServedFuture::new(self, started, cx.cancel.into_inner()))
        })
        .unwrap_or_else(|panic| {
            let error = Refusal::Error(self.encoded(&panic).into());
            Ok(ServedFuture::new(self, error.into(), None))
        })
    }

    /// The other side ends a reference. An id that names nothing is ignored, and
    /// so is the root's: whether 0 closes the connection is the link's to know.
    pub fn serve_release(&self, obj: u64) {
        let _scope = Scope::Short.enter(self);
        let ended = self.table.end(obj);
        // Nobody can be told of a panic in its drop.
        drop(guarded(|| drop(ended)));
    }

    /// The connection is over: at heph's end because nothing uses it any more, at
    /// the plugin's because heph said so, at either because the other side died.
    /// References are void from here on, and pending futures are woken.
    pub fn close(&self) {
        let _scope = Scope::Short.enter(self);
        // First the table: whoever is told `GONE` a little early leaves its
        // references to the close, which is right behind.
        let Ended { objects, wakers } = self.table.close();
        if let (End::Heph, Some(transport)) = (self.end, self.transport.get()) {
            transport.close();
        }
        for waker in wakers {
            drop(guarded(|| waker.wake()));
        }
        for object in objects {
            drop(guarded(|| drop(object)));
        }
    }

    pub(super) fn functions(&self) -> PortFns {
        let transport = self.transport.get();
        transport.map_or_else(PortFns::default, |transport| transport.functions())
    }

    /// References to this side's objects that the other side holds.
    pub fn live_objects(&self) -> usize {
        self.table.live()
    }

    /// A failure of the link itself, as `HEPH_ERR`.
    pub fn error(&self, text: &str) -> RawReply {
        RawReply::new(Status::ERR, self.encoded(text).into(), Vec::new())
    }
}

// For what is served.
impl Conn {
    fn encoded(&self, text: &str) -> Vec<u8> {
        // An encoder that panics leaves the error without a text.
        guarded(|| (self.encode)(text)).unwrap_or_default()
    }

    /// The object of a call, and its references. A failure has ended them,
    /// unless it is `GONE`: then close ends what is left of them.
    fn admit(&'static self, obj: u64, objs: &[u64]) -> Result<(Arc<dyn Object>, Refs), Status> {
        let object = self.table.get(obj);
        if let Err(Miss::Closed) = object {
            return Err(Status::GONE);
        }
        // Closed in between: the plugin's references among them are dropped in
        // here, but the gate is shut by now, so that does not reach the plugin.
        let refs = self.import(objs).map_err(|miss| match miss {
            Miss::Closed => Status::GONE,
            Miss::Unknown => Status::BAD_OBJECT,
        })?;
        match object {
            Ok(object) => Ok((object, refs)),
            Err(_) => Err(Status::BAD_OBJECT),
        }
    }

    pub(super) fn answer(&'static self, outcome: Outcome) -> RawReply {
        let (status, Message { data, refs }) = match outcome {
            Ok(message) => (Status::OK, message),
            Err(Refusal::Error(message)) => (Status::ERR, message),
            Err(Refusal::NoSuchOp) => return RawReply::status(Status::NO_SUCH_OP),
        };
        match self.export(refs) {
            Some(objs) => RawReply::new(status, data, objs),
            None => self
                .error("an answer's reference belongs to another plugin connection, or is missing"),
        }
    }

    /// What the references of a received message are. Every entry has an owner
    /// afterwards, or is ended.
    fn import(&'static self, objs: &[u64]) -> Result<Refs, Miss> {
        let mut failed = None;
        // All of them, also behind a bad one.
        let refs = objs
            .iter()
            .filter_map(|&entry| {
                let id = entry & !YOURS;
                let object = match entry & YOURS {
                    0 if id == 0 => Err(Miss::Unknown),
                    0 => Ok(Ref::Remote(Remote { conn: self, id })),
                    _ => self.table.end(id).map(Ref::Local),
                };
                object.map_err(|miss| failed = Some(miss)).ok()
            })
            .collect();
        match failed {
            None => Ok(refs),
            Some(_) if self.table.is_closed() => Err(Miss::Closed),
            Some(miss) => Err(miss),
        }
    }

    /// Passes references to the other side. `None`: one cannot be sent, and none
    /// has passed.
    fn export(&'static self, refs: Refs) -> Option<Vec<u64>> {
        let ours = |entry: &Option<Ref>| match entry {
            Some(Ref::Local(_)) => true,
            Some(Ref::Remote(remote)) => std::ptr::eq(remote.conn, self),
            // Leaving it out would move the ones behind it.
            None => false,
        };
        if !refs.0.iter().all(ours) {
            return None;
        }
        Some(
            refs.0
                .into_iter()
                .flatten()
                .map(|entry| match entry {
                    Ref::Local(object) => self.table.export(object),
                    Ref::Remote(remote) => {
                        // Given back, so it is not released.
                        std::mem::ManuallyDrop::new(remote).id | YOURS
                    }
                })
                .collect(),
        )
    }
}

// For what this side calls.
impl Conn {
    /// `None` once the close was asked for.
    fn enter(&'static self) -> Option<Use> {
        let slot = match &self.gate {
            Some(gate) => Some(gate.enter()?),
            None => None,
        };
        Some(Use { conn: self, slot })
    }

    fn enter_late(&'static self) -> Option<Use> {
        let slot = match &self.gate {
            Some(gate) => Some(gate.enter_late()?),
            None => None,
        };
        Some(Use { conn: self, slot })
    }

    pub(super) fn call(
        &'static self,
        id: u64,
        op: u32,
        data: &[u8],
        refs: Refs,
    ) -> Result<Message, Failure> {
        Scope::assert_may_call(self);
        let (Some(_used), Some(transport)) = (self.enter(), self.transport.get()) else {
            return Err(Failure::Gone);
        };
        let objs = self.export(refs).ok_or(Failure::BadRef)?;
        self.receive(transport.call(id, op, data, &objs))
    }

    pub(super) fn notify(&'static self, id: u64, op: u32, data: &[u8]) {
        if let (Some(_used), Some(transport)) = (self.enter(), self.transport.get()) {
            transport.notify(id, op, data);
        }
    }

    pub(super) fn start(&'static self, id: u64, op: u32, data: &[u8], refs: Refs) -> ReplyFuture {
        Scope::assert_may_call(self);
        let (Some(used), Some(transport)) = (self.enter(), self.transport.get()) else {
            return ReplyFuture::failed(Failure::Gone);
        };
        match self.export(refs) {
            Some(objs) => ReplyFuture::running(transport.start(id, op, data, &objs), used),
            None => ReplyFuture::failed(Failure::BadRef),
        }
    }

    pub(super) fn release(&'static self, id: u64) {
        if let (Some(_used), Some(transport)) = (self.enter_late(), self.transport.get()) {
            transport.release(id);
        }
    }

    pub(super) fn ask_to_close(&'static self) {
        match &self.gate {
            Some(gate) if !gate.close() => {}
            _ => self.close(),
        }
    }

    pub(super) fn receive(&'static self, reply: RawReply) -> Result<Message, Failure> {
        if let Some(why) = reply.broken {
            return Err(Failure::Broken(why));
        }
        match reply.status {
            Status::OK | Status::ERR => {}
            Status::NO_SUCH_OP => return Err(Failure::NoSuchOp),
            Status::BAD_OBJECT => return Err(Failure::BadObject),
            Status::GONE => return Err(Failure::Gone),
            Status(other) => return Err(Failure::Unknown(other)),
        }
        let refs = self.import(&reply.objs).map_err(|miss| match miss {
            // The reply came through, but what it refers to is void.
            Miss::Closed => Failure::Gone,
            Miss::Unknown => Failure::Broken("it refers to an object that does not exist"),
        })?;
        let message = Message {
            data: reply.data,
            refs,
        };
        match reply.status {
            Status::OK => Ok(message),
            _ => Err(Failure::Error(message)),
        }
    }
}
