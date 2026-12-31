//! `heph_port` and `heph_future`, both ways: the functions that serve a
//! [`Conn`], and the [`Transport`] that calls the other side's.

use super::raw::*;
use super::{PortFns, msg, tables, waker};
use crate::link::wire::{Conn, End, RawReply, ServedFuture, Status, Transport};
use std::ffi::c_void;
use std::mem::offset_of;
use std::ptr::without_provenance_mut;
use std::task::{Context, Poll};

// ---- What this side serves.

/// How the other side calls `conn`.
pub(super) fn serve(conn: &'static Conn) -> HephPort {
    HephPort {
        ctx: (&raw const *conn).cast_mut().cast(),
        vt: tables::port(conn.end()),
    }
}

/// # Safety
/// `ctx` is that of a port made by [`serve`].
pub(super) unsafe fn conn(ctx: *mut c_void) -> &'static Conn {
    // SAFETY: `serve` took it from a `&'static Conn`, and only shared access is
    // ever made of it.
    unsafe { &*ctx.cast_const().cast::<Conn>() }
}

pub(super) unsafe extern "C" fn call(
    ctx: *mut c_void,
    obj: u64,
    op: u32,
    req: *const HephMsg,
    reply: *mut HephMsg,
) -> i32 {
    // SAFETY: the port is one of ours.
    let conn = unsafe { conn(ctx) };
    // SAFETY: a request is valid until this returns.
    let answer = match unsafe { request(req) } {
        Some((data, objs)) => conn.serve_call(obj, op, data, objs),
        None => RawReply::status(Status::BAD_OBJECT),
    };
    // SAFETY: the caller zeroed its reply (rule "Messages").
    unsafe { msg::write(reply, answer) }
}

pub(super) unsafe extern "C" fn start(
    ctx: *mut c_void,
    obj: u64,
    op: u32,
    req: *const HephMsg,
) -> HephFuture {
    // SAFETY: the port is one of ours.
    let conn = unsafe { conn(ctx) };
    // SAFETY: a request is valid until this returns.
    let Some((data, objs)) = (unsafe { request(req) }) else {
        return over(Status::BAD_OBJECT);
    };
    match conn.serve_start(obj, op, data, objs) {
        Ok(future) => HephFuture {
            data: Box::into_raw(Box::new(future)).cast(),
            vt: tables::future(),
        },
        Err(status) => over(status),
    }
}

pub(super) unsafe extern "C" fn release(ctx: *mut c_void, obj: u64) {
    // SAFETY: the port is one of ours.
    let conn = unsafe { conn(ctx) };
    match (obj, conn.end()) {
        (0, End::Plugin) => conn.close(),
        (0, End::Heph) => {}
        _ => conn.serve_release(obj),
    }
}

/// `None`: the message's memory cannot exist. The header's rules forbid such a
/// message, so any answer is right that does not read it.
///
/// # Safety
/// `req` points at a request that stays valid during `'a`.
unsafe fn request<'a>(req: *const HephMsg) -> Option<(&'a [u8], &'a [u64])> {
    // SAFETY: the caller's promise; `heph_msg` never grows.
    let req: &'a HephMsg = unsafe { &*req };
    // SAFETY: both arrays live as long as the request.
    let data = unsafe { msg::borrow(req.data, req.len) }?;
    // SAFETY: as above.
    let objs = unsafe { msg::borrow(req.objs, req.nobjs) }?;
    Some((data, objs))
}

/// # Safety
/// `data` is that of a future with the table [`tables::future`], not dropped yet,
/// and none of its functions runs.
unsafe fn served<'a>(data: *mut c_void) -> &'a mut ServedFuture {
    // SAFETY: rule "Futures and wakers": its functions never run concurrently or
    // inside one another, so this reference is the only one.
    unsafe { &mut *data.cast::<ServedFuture>() }
}

pub(super) unsafe extern "C" fn poll(
    data: *mut c_void,
    w: *const HephWaker,
    reply: *mut HephMsg,
) -> i32 {
    // SAFETY: a future of ours, and its functions run one at a time.
    let future = unsafe { served(data) };
    // SAFETY: the waker is lent for this `poll`.
    let lent = unsafe { &*w };
    // SAFETY: as above.
    match unsafe { waker::borrow(lent, |waker| future.poll(waker)) } {
        Poll::Pending => HEPH_PENDING,
        // SAFETY: the caller zeroed its reply.
        Poll::Ready(answer) => unsafe { msg::write(reply, answer) },
    }
}

pub(super) unsafe extern "C" fn cancel(data: *mut c_void, why: *const HephMsg) {
    // SAFETY: a future of ours, and its functions run one at a time.
    let future = unsafe { served(data) };
    // SAFETY: `why` is valid until this returns, and carries no objects.
    let why = unsafe { request(why) };
    future.cancel(why.map_or(&[], |(data, _)| data));
}

pub(super) unsafe extern "C" fn drop_future(data: *mut c_void) {
    // SAFETY: `start` made the box, and a future is dropped exactly once. Its
    // drop does not unwind.
    drop(unsafe { Box::from_raw(data.cast::<ServedFuture>()) });
}

/// A future that is over before it begins.
fn over(status: Status) -> HephFuture {
    HephFuture {
        data: without_provenance_mut(usize::try_from(status.0).unwrap_or_default()),
        vt: tables::over(),
    }
}

pub(super) unsafe extern "C" fn poll_over(
    data: *mut c_void,
    _: *const HephWaker,
    _: *mut HephMsg,
) -> i32 {
    i32::try_from(data.addr()).unwrap_or(HEPH_GONE)
}
pub(super) unsafe extern "C" fn cancel_over(_: *mut c_void, _: *const HephMsg) {}
pub(super) unsafe extern "C" fn drop_over(_: *mut c_void) {}

// ---- What this side calls.

/// One function of a first version's table.
macro_rules! slot {
    ($vt:expr, $member:ident) => {
        // SAFETY: `$vt` is a live table of at least the first version: a port's is
        // checked at the connect, and rule "Growth" says it of a future's. Only
        // this slot is read, through a raw pointer.
        unsafe { (&raw const (*$vt).$member).read() }
    };
}

/// The size of the first version's `heph_port_vt`, below which a port is broken.
/// It never changes, so it is not the size of the table in this header. With
/// that size, a heph whose header has one more function would refuse every
/// plugin built before it.
pub(super) const FIRST_PORT_SIZE: usize = offset_of!(HephPortVt, release) + size_of::<usize>();

/// The other side's port. The first version's functions are read once: a table
/// is constant.
pub(super) struct PeerPort {
    ctx: *mut c_void,
    call: unsafe extern "C" fn(*mut c_void, u64, u32, *const HephMsg, *mut HephMsg) -> i32,
    start: unsafe extern "C" fn(*mut c_void, u64, u32, *const HephMsg) -> HephFuture,
    release: unsafe extern "C" fn(*mut c_void, u64),
    functions: PortFns,
}

// SAFETY: rule "Threads, lifetime, failure": any port function may be called from
// any thread.
unsafe impl Send for PeerPort {}
// SAFETY: as above, and concurrently.
unsafe impl Sync for PeerPort {}

impl PeerPort {
    /// Refuses a port whose table is too short, or without one of the first
    /// version's functions.
    ///
    /// # Safety
    /// `port` was handed across the entry, and its table, if there is one, starts
    /// with its size and lives until the process exits.
    pub(super) unsafe fn new(port: HephPort) -> Result<Self, &'static str> {
        let words = port.vt.cast::<usize>();
        if words.is_null() || !words.is_aligned() {
            return Err("its port has no table");
        }
        // SAFETY: every table starts with its size.
        if unsafe { words.read() } < FIRST_PORT_SIZE {
            return Err("the table of its port is smaller than the first version's");
        }
        // As words: a NULL read as a function would be undefined behaviour. An
        // added function may be NULL, and is not looked at.
        for slot in 1..FIRST_PORT_SIZE / size_of::<usize>() {
            // SAFETY: `size` covers the slot.
            let at = unsafe { words.add(slot) }.cast::<*const c_void>();
            // SAFETY: as above.
            if unsafe { at.read() }.is_null() {
                return Err("the table of its port lacks a function of the first version");
            }
        }
        let vt = port.vt;
        Ok(Self {
            ctx: port.ctx,
            // Covered by `size`, and not NULL.
            call: slot!(vt, call),
            start: slot!(vt, start),
            release: slot!(vt, release),
            // SAFETY: a live table; its size was read above.
            functions: unsafe { tables::added(vt) },
        })
    }
}

// `Conn` calls these only while the port may be used: at heph's end its gate is
// open, and the plugin's end gets a `Peer` only with heph's first call.
impl Transport for PeerPort {
    fn functions(&self) -> PortFns {
        self.functions
    }

    fn call(&self, obj: u64, op: u32, data: &[u8], objs: &[u64]) -> RawReply {
        let mut reply = HephMsg::EMPTY;
        let request = msg::lend(data, objs);
        // SAFETY: the port may be used; the request outlives the call, and the
        // reply is zeroed.
        let status = unsafe { (self.call)(self.ctx, obj, op, &raw const request, &raw mut reply) };
        // SAFETY: `reply` is what that call may have written.
        unsafe { msg::receive(status, reply) }
    }

    fn notify(&self, obj: u64, op: u32, data: &[u8]) {
        // A one-way op is a `call` whose reply is empty. If the reply is not
        // empty, the drop frees it.
        drop(self.call(obj, op, data, &[]));
    }

    fn start(&self, obj: u64, op: u32, data: &[u8], objs: &[u64]) -> ForeignFuture {
        let request = msg::lend(data, objs);
        // SAFETY: as in `call`.
        ForeignFuture(unsafe { (self.start)(self.ctx, obj, op, &raw const request) })
    }

    fn release(&self, obj: u64) {
        // SAFETY: `Conn` ends a reference it holds, once. 0 is never one.
        unsafe { (self.release)(self.ctx, obj) }
    }

    fn close(&self) {
        // SAFETY: at heph's end, once, when nothing of the port runs and all its
        // futures are dropped (rule "Connections").
        unsafe { (self.release)(self.ctx, 0) }
    }
}

/// A future of the other side. Its drop abandons the op.
pub struct ForeignFuture(HephFuture);

// SAFETY: rule "Futures and wakers": it may move between threads between calls.
unsafe impl Send for ForeignFuture {}

impl ForeignFuture {
    /// `ReplyFuture` drops it right after an answer, so it is not polled again.
    /// `conn` is the connection that it came from.
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>, conn: &'static Conn) -> Poll<RawReply> {
        let waker = waker::Lent::new(cx.waker(), conn);
        let lent = waker.lend();
        let mut reply = HephMsg::EMPTY;
        let poll = slot!(self.0.vt, poll);
        // SAFETY: `&mut self` keeps its functions apart. The waker is lent for
        // this call, and the reply is zeroed.
        match unsafe { poll(self.0.data, &raw const lent, &raw mut reply) } {
            HEPH_PENDING => Poll::Pending,
            // SAFETY: `reply` is what that call may have written.
            status => Poll::Ready(unsafe { msg::receive(status, reply) }),
        }
    }

    pub(crate) fn cancel(&mut self, why: &[u8]) {
        let why = msg::lend(why, &[]);
        let cancel = slot!(self.0.vt, cancel);
        // SAFETY: as in `poll`; it has not answered yet.
        unsafe { cancel(self.0.data, &raw const why) }
    }
}

impl Drop for ForeignFuture {
    fn drop(&mut self) {
        let drop = slot!(self.0.vt, drop);
        // SAFETY: exactly once, and nothing else of it runs.
        unsafe { drop(self.0.data) }
    }
}
