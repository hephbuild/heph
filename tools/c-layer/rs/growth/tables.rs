//! This side's tables, each right before memory that cannot be read. Those of the
//! first header are the real ones, copied.

use super::raw::*;
use crate::guard::place;
use crate::link::wire::End;
use std::sync::OnceLock;

/// Tables are constant and live until exit, so each is made once.
macro_rules! table {
    ($name:ident, $ty:ty, $make:expr) => {
        pub fn $name() -> *const $ty {
            static AT: OnceLock<usize> = OnceLock::new();
            let at = *AT.get_or_init(|| place::<$ty>($make).expose_provenance());
            std::ptr::with_exposed_provenance(at)
        }
    };
}

/// This side's port, as `side_variant` wants it.
pub(super) fn port(end: End) -> *const HephPortVt {
    match (crate::variant(), end) {
        ("short", _) => short().cast(),
        (_, End::Heph) => heph(),
        (_, End::Plugin) => plugin(),
    }
}

// Without its last function of the first version.
table!(short, [usize; 3], {
    let (call, start) = (super::port::call, super::port::start);
    [24, call as *const () as usize, start as *const () as usize]
});

#[cfg(not(grown))]
mod version {
    use super::super::{raw::*, tables_1};
    use super::*;
    pub(in super::super) use tables_1::added;
    pub use tables_1::{PortFn, PortFns};

    macro_rules! copies {
        ($($name:ident, $ty:ty, $from:expr;)*) => {
            // SAFETY: the real table is a static, whole and readable.
            $(table!($name, $ty, unsafe { $from.read() });)*
        };
    }
    copies! {
        heph, HephPortVt, tables_1::port(End::Heph);
        plugin, HephPortVt, tables_1::port(End::Plugin);
        future, HephFutureVt, tables_1::future();
        over, HephFutureVt, tables_1::over();
        lent, HephWakerVt, tables_1::lent();
        owned, HephWakerVt, tables_1::owned();
        nobody, HephWakerVt, tables_1::nobody();
    }
}

#[cfg(grown)]
mod version {
    use super::super::{port, raw::*, waker};
    use super::*;
    use crate::capi_member;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    use std::task::Waker;

    fn port_table(fd: Option<unsafe extern "C" fn(*mut c_void, u64) -> i32>) -> HephPortVt {
        HephPortVt {
            size: size_of::<HephPortVt>(),
            call: port::call,
            start: port::start,
            release: port::release,
            fd,
        }
    }
    table!(heph, HephPortVt, {
        port_table((crate::variant() != "null").then_some(fd as _))
    });
    // Only that variant of a plugin has a feature for `fd`.
    table!(plugin, HephPortVt, {
        port_table((crate::variant() == "provides").then_some(fd as _))
    });

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PortFn {
        Fd,
    }

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct PortFns {
        fd: bool,
    }

    impl PortFns {
        pub fn has(self, function: PortFn) -> bool {
            match function {
                PortFn::Fd => self.fd,
            }
        }
    }

    pub(in super::super) unsafe fn added(vt: *const HephPortVt) -> PortFns {
        // SAFETY: the caller's promise.
        let fd = unsafe { capi_member!(HephPortVt, vt, fd) }.flatten();
        PortFns { fd: fd.is_some() }
    }

    /// Asks the object itself, through an op that never crosses.
    unsafe extern "C" fn fd(ctx: *mut c_void, obj: u64) -> i32 {
        // SAFETY: the port is one of ours.
        let conn = unsafe { port::conn(ctx) };
        let reply = conn.serve_call(obj, crate::FD, &[], &[]);
        reply.data[..].try_into().map_or(-1, i32::from_ne_bytes)
    }

    table!(
        future,
        HephFutureVt,
        HephFutureVt {
            size: size_of::<HephFutureVt>(),
            poll,
            cancel: port::cancel,
            drop: port::drop_future,
            progress: Some(progress),
        }
    );
    table!(
        over,
        HephFutureVt,
        HephFutureVt {
            size: size_of::<HephFutureVt>(),
            poll: port::poll_over,
            cancel: port::cancel_over,
            drop: port::drop_over,
            progress: None,
        }
    );

    unsafe extern "C" fn progress(_: *mut c_void) -> i32 {
        7
    }

    /// The real one, and `wake_many` where heph's waker has it.
    unsafe extern "C" fn poll(data: *mut c_void, w: *const HephWaker, reply: *mut HephMsg) -> i32 {
        // SAFETY: passed on as it came. The waker is lent, and its clone is ended.
        unsafe {
            let status = port::poll(data, w, reply);
            if status == HEPH_PENDING {
                let own = (capi_member!(HephWakerVt, (*w).vt, clone).unwrap())((*w).data);
                let many = if crate::variant() == "broken-waker" {
                    (&raw const (*own.vt).wake_many).read()
                } else {
                    capi_member!(HephWakerVt, own.vt, wake_many).flatten()
                };
                if let Some(many) = many {
                    many(own.data, 1);
                }
                (capi_member!(HephWakerVt, own.vt, drop).unwrap())(own.data);
            }
            status
        }
    }

    /// How often `wake_many` was called, which here does nothing else.
    pub static MANY: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn wake_many(_: *const c_void, n: u32) {
        MANY.fetch_add(n, SeqCst);
    }

    table!(
        lent,
        HephWakerVt,
        HephWakerVt {
            size: size_of::<HephWakerVt>(),
            clone: waker::clone::<&Waker>,
            wake: waker::wake_by_ref::<&Waker>,
            wake_by_ref: waker::wake_by_ref::<&Waker>,
            drop: waker::nothing,
            wake_many: Some(wake_many),
        }
    );
    table!(
        owned,
        HephWakerVt,
        HephWakerVt {
            size: size_of::<HephWakerVt>(),
            clone: waker::clone::<Waker>,
            wake: waker::wake,
            wake_by_ref: waker::wake_by_ref::<Waker>,
            drop: waker::drop_owned,
            wake_many: Some(wake_many),
        }
    );
    table!(
        nobody,
        HephWakerVt,
        HephWakerVt {
            size: size_of::<HephWakerVt>(),
            clone: waker::clone_nobody,
            wake: waker::nothing,
            wake_by_ref: waker::nothing,
            drop: waker::nothing,
            wake_many: None,
        }
    );
}

#[cfg(grown)]
pub use version::MANY;
pub use version::{PortFn, PortFns};
pub(super) use version::{added, future, lent, nobody, over, owned};
use version::{heph, plugin};
