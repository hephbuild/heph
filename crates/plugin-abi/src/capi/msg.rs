//! `heph_msg`, both ways.

use super::raw::HephMsg;
use crate::link::Payload;
use crate::link::wire::{RawReply, Status};

/// The memory of `len` values of `T` that a peer names. `None`: no such memory
/// can exist, so the peer is broken.
///
/// # Safety
/// Unless `len` is 0, `at` points at `len` values that are neither freed nor
/// changed during `'a` (rule "Messages").
pub(super) unsafe fn borrow<'a, T>(at: *const T, len: usize) -> Option<&'a [T]> {
    if len == 0 {
        return Some(&[]); // "a pointer with length 0 is not read"
    }
    let bytes = len.checked_mul(size_of::<T>())?;
    if at.is_null() || !at.is_aligned() || isize::try_from(bytes).is_err() {
        return None;
    }
    // SAFETY: the caller's promise; the pointer and the length are possible ones.
    Some(unsafe { std::slice::from_raw_parts(at, len) })
}

/// A borrowed message (a request, a hello, a `why`) of this side.
pub(super) fn lend(data: &[u8], objs: &[u64]) -> HephMsg {
    HephMsg {
        data: data.as_ptr(),
        len: data.len(),
        objs: objs.as_ptr(),
        nobjs: objs.len(),
        ..HephMsg::EMPTY
    }
}

/// A reply in the other side's memory. Dropping it releases it.
#[derive(Debug)]
pub struct ForeignMsg(HephMsg);

// SAFETY: rule "Messages": it is released from any thread, and does not change
// until then.
unsafe impl Send for ForeignMsg {}
// SAFETY: as above; it is only read through a shared reference.
unsafe impl Sync for ForeignMsg {}

impl ForeignMsg {
    /// # Safety
    /// `message` is a reply that the other side wrote, and nobody else releases
    /// it.
    pub(super) unsafe fn new(message: HephMsg) -> Self {
        Self(message)
    }

    fn try_data(&self) -> Option<&[u8]> {
        // SAFETY: a reply stays valid until released, which only `drop` does.
        unsafe { borrow(self.0.data, self.0.len) }
    }

    pub(crate) fn data(&self) -> &[u8] {
        self.try_data().unwrap_or_default()
    }

    fn objs(&self) -> Option<&[u64]> {
        // SAFETY: as in `try_data`.
        unsafe { borrow(self.0.objs, self.0.nobjs) }
    }
}

impl Drop for ForeignMsg {
    fn drop(&mut self) {
        if let Some(release) = self.0.release {
            // SAFETY: rule "Messages": exactly once, from any thread, on a struct
            // that may have moved.
            unsafe { release(&raw mut self.0) }
        }
    }
}

/// What a peer answered.
///
/// # Safety
/// `message` was all zero, and then passed to the function that returned
/// `status`.
pub(super) unsafe fn receive(status: i32, message: HephMsg) -> RawReply {
    let status = Status(status);
    if !status.has_reply() {
        return RawReply::status(status);
    }
    // SAFETY: with these two statuses the callee wrote a reply, and it is ours.
    let message = unsafe { ForeignMsg::new(message) };
    match (message.try_data(), message.objs()) {
        (Some(_), Some(objs)) => {
            let objs = objs.to_vec();
            RawReply::new(status, message.into(), objs)
        }
        _ => RawReply::broken("its memory is impossible"),
    }
}

/// What a reply points at.
struct Owner {
    data: Payload,
    objs: Vec<u64>,
}

unsafe extern "C" fn release_owner(message: *mut HephMsg) {
    // SAFETY: rule "Messages": the caller passes the struct it got from `write`.
    let owner = unsafe { (*message).owner }.cast::<Owner>();
    // SAFETY: `write` made it with `Box::into_raw`, and this is called once.
    // Nothing in it unwinds: it frees memory, or releases another reply.
    drop(unsafe { Box::from_raw(owner) });
}

/// Hands a reply to the peer. The struct is written only with a status that has
/// a reply, and an empty reply is the zeroed struct as it is.
///
/// # Safety
/// `out` points at the caller's zeroed `heph_msg`.
pub(super) unsafe fn write(out: *mut HephMsg, reply: RawReply) -> i32 {
    let RawReply {
        status, data, objs, ..
    } = reply;
    if status.has_reply() && !(data.is_empty() && objs.is_empty()) {
        let owner = Box::into_raw(Box::new(Owner { data, objs }));
        // SAFETY: just made, and not shared yet.
        let held = unsafe { &*owner };
        let message = HephMsg {
            owner: owner.cast(),
            release: Some(release_owner),
            ..lend(&held.data, &held.objs)
        };
        // SAFETY: the caller's promise.
        unsafe { out.write(message) };
    }
    status.0
}
