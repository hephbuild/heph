//! `heph_waker`, both ways. A waker is lent to each `poll`, and only a side that
//! keeps it allocates.

use super::raw::HephWaker;
use super::tables;
use crate::link::{Conn, Scope, guarded};
use std::borrow::Borrow;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::null;
use std::sync::Arc;
use std::task::{RawWaker, RawWakerVTable, Wake, Waker};

// ---- A waker of this side, for the other.

fn nobody() -> HephWaker {
    HephWaker {
        data: null(),
        vt: tables::nobody(),
    }
}

/// A waker that the other side of `conn` has: a `Lent<&Waker>` for the length of a
/// `poll`, a boxed `Lent<Waker>` as a clone.
pub(super) struct Lent<W> {
    waker: W,
    conn: &'static Conn,
}

impl<'a> Lent<&'a Waker> {
    pub(super) fn new(waker: &'a Waker, conn: &'static Conn) -> Self {
        Self { waker, conn }
    }

    /// It holds a pointer to `self`.
    pub(super) fn lend(&self) -> HephWaker {
        HephWaker {
            data: (&raw const *self).cast(),
            vt: tables::lent(),
        }
    }
}

/// Runs code of the executor, which made the waker. Its panic must not unwind
/// into the other side, and is dropped, because no caller can receive it.
fn quietly(conn: &Conn, f: impl FnOnce()) {
    let _scope = Scope::Short.enter(conn);
    drop(guarded(f));
}

/// `W` is the `W` of the [`Lent`] that `data` points at. Each table fixes it, here
/// and for [`wake_by_ref`].
pub(super) unsafe extern "C" fn clone<W: Borrow<Waker>>(data: *const c_void) -> HephWaker {
    // SAFETY: the data of a waker that has not ended points at its `Lent`.
    let Lent { waker, conn } = unsafe { &*data.cast::<Lent<W>>() };
    let mut cloned = nobody();
    quietly(conn, || {
        let owned = Lent {
            waker: waker.borrow().clone(),
            conn,
        };
        cloned = HephWaker {
            data: Box::into_raw(Box::new(owned)).cast_const().cast(),
            vt: tables::owned(),
        };
    });
    cloned
}

pub(super) unsafe extern "C" fn wake_by_ref<W: Borrow<Waker>>(data: *const c_void) {
    // SAFETY: as in `clone`.
    let Lent { waker, conn } = unsafe { &*data.cast::<Lent<W>>() };
    quietly(conn, || waker.borrow().wake_by_ref());
}

pub(super) unsafe extern "C" fn wake(data: *const c_void) {
    // SAFETY: `clone` made the box, and a clone ends once, in here or in
    // `drop_owned` (rule "Futures and wakers").
    let owned = unsafe { Box::from_raw(data.cast_mut().cast::<Lent<Waker>>()) };
    quietly(owned.conn, || owned.waker.wake());
}

pub(super) unsafe extern "C" fn drop_owned(data: *const c_void) {
    // SAFETY: as in `wake`.
    let owned = unsafe { Box::from_raw(data.cast_mut().cast::<Lent<Waker>>()) };
    quietly(owned.conn, || drop(owned.waker));
}

pub(super) unsafe extern "C" fn clone_nobody(_: *const c_void) -> HephWaker {
    nobody()
}

pub(super) unsafe extern "C" fn nothing(_: *const c_void) {}

// ---- A waker of the other side, for this one.

/// The slot of the first version's waker table.
macro_rules! slot {
    ($waker:expr, $member:ident) => {
        // SAFETY: every waker comes with a live table of at least the first
        // version (rule "Growth"). One slot is read, through a raw pointer.
        unsafe { (&raw const (*$waker.vt).$member).read() }
    };
}

/// Lends the other side's waker to `f` as a `Waker`, which allocates only when
/// it is cloned.
///
/// # Safety
/// `waker` is one the other side lent to the `poll` that this runs in.
pub(super) unsafe fn borrow<R>(waker: &HephWaker, f: impl FnOnce(&Waker) -> R) -> R {
    static BORROWED: RawWakerVTable =
        RawWakerVTable::new(lent_clone, lent_wake, lent_wake, lent_drop);
    let raw = RawWaker::new((&raw const *waker).cast(), &BORROWED);
    // SAFETY: the table keeps the contract of `RawWakerVTable`: a clone owns
    // what it points at, its functions may be called from any thread, and a
    // borrowed one owns nothing, so its drop does nothing.
    let waker = unsafe { Waker::from_raw(raw) };
    f(&waker)
}

unsafe fn lent_clone(data: *const ()) -> RawWaker {
    // SAFETY: `data` is the `&HephWaker` of `borrow`, alive while its `f` runs.
    let lent = unsafe { &*data.cast::<HephWaker>() };
    let clone = slot!(lent, clone);
    // SAFETY: `clone` may be called on a lent waker, from any thread.
    let cloned = Foreign(unsafe { clone(lent.data) });
    let owned = ManuallyDrop::new(Waker::from(Arc::new(cloned)));
    RawWaker::new(owned.data(), owned.vtable())
}

unsafe fn lent_wake(data: *const ()) {
    // SAFETY: as in `lent_clone`.
    let lent = unsafe { &*data.cast::<HephWaker>() };
    let wake_by_ref = slot!(lent, wake_by_ref);
    // SAFETY: `wake_by_ref` may be called on a lent waker, from any thread.
    unsafe { wake_by_ref(lent.data) }
}

unsafe fn lent_drop(_: *const ()) {}

/// A clone, which this side has to end.
struct Foreign(HephWaker);

// SAFETY: rule "Futures and wakers": waker functions may be called from any
// thread.
unsafe impl Send for Foreign {}
// SAFETY: as above, and concurrently.
unsafe impl Sync for Foreign {}

impl Wake for Foreign {
    fn wake(self: Arc<Self>) {
        match Arc::try_unwrap(self) {
            Ok(last) => {
                let waker = ManuallyDrop::new(last);
                let wake = slot!(waker.0, wake);
                // SAFETY: it ends the clone, in place of the drop.
                unsafe { wake(waker.0.data) }
            }
            Err(shared) => shared.wake_by_ref(),
        }
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let wake_by_ref = slot!(self.0, wake_by_ref);
        // SAFETY: the clone lives as long as `self`.
        unsafe { wake_by_ref(self.0.data) }
    }
}

impl Drop for Foreign {
    fn drop(&mut self) {
        let drop = slot!(self.0, drop);
        // SAFETY: a clone ends once: here, or in `wake`, which skips this.
        unsafe { drop(self.0.data) }
    }
}
