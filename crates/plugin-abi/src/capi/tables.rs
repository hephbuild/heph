//! Every table that this side hands across.
//!
//! A function added to the header gets its slot filled here, and only here. The
//! rest of this module and of [`link`](crate::link) compiles against a grown
//! header as it is; `capi::growth_tests` does that.

use super::raw::*;
use super::{port, waker};
use crate::link::wire::End;
use std::task::Waker;

/// A function that the header added to `heph_port_vt` after its first version.
/// There is none yet. The first one goes here, into [`PortFns`] and into
/// [`added`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortFn {}

/// The added functions that the other side's port has.
///
/// A link does not know which feature needs which. The protocol does: when a
/// feature is on and its function is missing, the other side is broken (rule
/// "Growth"), and the protocol refuses the connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortFns {}

impl PortFns {
    pub fn has(self, function: PortFn) -> bool {
        match function {}
    }
}

/// The added functions of a port. Each is read with `capi_member!`: the table of
/// a peer built before it ends earlier.
///
/// # Safety
/// `vt` is a live table that starts with its size.
pub(super) unsafe fn added(_vt: *const HephPortVt) -> PortFns {
    PortFns {}
}

/// The table of this side's port. `end` counts for an added function: its slot
/// is NULL at an end that has no feature for it (rule "Growth").
pub(super) fn port(end: End) -> *const HephPortVt {
    const FIRST_VERSION: HephPortVt = HephPortVt {
        size: size_of::<HephPortVt>(),
        call: port::call,
        start: port::start,
        release: port::release,
    };
    static HEPH: HephPortVt = FIRST_VERSION;
    static PLUGIN: HephPortVt = FIRST_VERSION;
    match end {
        End::Heph => &raw const HEPH,
        End::Plugin => &raw const PLUGIN,
    }
}

/// For a future whose `data` is a `Box<ServedFuture>`.
pub(super) fn future() -> *const HephFutureVt {
    static FUTURE: HephFutureVt = HephFutureVt {
        size: size_of::<HephFutureVt>(),
        poll: port::poll,
        cancel: port::cancel,
        drop: port::drop_future,
    };
    &raw const FUTURE
}

/// For a future that was over before it began: `data` is its status, and
/// nothing is allocated.
pub(super) fn over() -> *const HephFutureVt {
    static OVER: HephFutureVt = HephFutureVt {
        size: size_of::<HephFutureVt>(),
        poll: port::poll_over,
        cancel: port::cancel_over,
        drop: port::drop_over,
    };
    &raw const OVER
}

/// For the waker lent to a `poll`: `data` is a `&Lent<&Waker>`.
pub(super) fn lent() -> *const HephWakerVt {
    static LENT: HephWakerVt = HephWakerVt {
        size: size_of::<HephWakerVt>(),
        clone: waker::clone::<&Waker>,
        // The other side may not call `wake` or `drop` on a lent waker. If it does,
        // the waker does not end, because it belongs to this side.
        wake: waker::wake_by_ref::<&Waker>,
        wake_by_ref: waker::wake_by_ref::<&Waker>,
        drop: waker::nothing,
    };
    &raw const LENT
}

/// For a clone: `data` is a `Box<Lent<Waker>>`.
pub(super) fn owned() -> *const HephWakerVt {
    static OWNED: HephWakerVt = HephWakerVt {
        size: size_of::<HephWakerVt>(),
        clone: waker::clone::<Waker>,
        wake: waker::wake,
        wake_by_ref: waker::wake_by_ref::<Waker>,
        drop: waker::drop_owned,
    };
    &raw const OWNED
}

/// For the clone of a waker whose own clone panicked.
pub(super) fn nobody() -> *const HephWakerVt {
    static NOBODY: HephWakerVt = HephWakerVt {
        size: size_of::<HephWakerVt>(),
        clone: waker::clone_nobody,
        wake: waker::nothing,
        wake_by_ref: waker::nothing,
        drop: waker::nothing,
    };
    &raw const NOBODY
}
