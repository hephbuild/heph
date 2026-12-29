//! `heph_plugin.h` in Rust, name by name. `capi::rust_matches_the_header`
//! compares every member with the header's text.
//!
//! This file uses nothing but `core`, so that a test can compile it alone with
//! `rustc -O` and check that no slot is read before `size` allows it.

use core::ffi::c_void;

/// `heph_msg`. Fixed forever.
#[repr(C)]
#[derive(Debug)]
pub struct HephMsg {
    pub data: *const u8,
    pub len: usize,
    pub objs: *const u64,
    pub nobjs: usize,
    pub owner: *mut c_void,
    pub release: Option<unsafe extern "C" fn(arg: *mut HephMsg)>,
}

impl HephMsg {
    /// What a caller passes for a reply: all zero.
    pub const EMPTY: Self = Self {
        data: core::ptr::null(),
        len: 0,
        objs: core::ptr::null(),
        nobjs: 0,
        owner: core::ptr::null_mut(),
        release: None,
    };
}

/// `heph_waker`. Fixed forever.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HephWaker {
    pub data: *const c_void,
    pub vt: *const HephWakerVt,
}

/// `heph_future`. Fixed forever.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HephFuture {
    pub data: *mut c_void,
    pub vt: *const HephFutureVt,
}

/// `heph_port`. Fixed forever.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HephPort {
    pub ctx: *mut c_void,
    pub vt: *const HephPortVt,
}

/// `heph_waker_vt`. Grows at the end: a peer's is read with [`member!`](crate::capi_member) only.
#[repr(C)]
#[derive(Debug)]
pub struct HephWakerVt {
    pub size: usize,
    pub clone: unsafe extern "C" fn(data: *const c_void) -> HephWaker,
    pub wake: unsafe extern "C" fn(data: *const c_void),
    pub wake_by_ref: unsafe extern "C" fn(data: *const c_void),
    pub drop: unsafe extern "C" fn(data: *const c_void),
}

/// `heph_future_vt`. Grows at the end: a peer's is read with [`member!`](crate::capi_member) only.
#[repr(C)]
#[derive(Debug)]
pub struct HephFutureVt {
    pub size: usize,
    pub poll: unsafe extern "C" fn(
        data: *mut c_void,
        waker: *const HephWaker,
        reply: *mut HephMsg,
    ) -> i32,
    pub cancel: unsafe extern "C" fn(data: *mut c_void, why: *const HephMsg),
    pub drop: unsafe extern "C" fn(data: *mut c_void),
}

/// `heph_port_vt`. Grows at the end: a peer's is read with [`member!`](crate::capi_member) only.
#[repr(C)]
#[derive(Debug)]
pub struct HephPortVt {
    pub size: usize,
    pub call: unsafe extern "C" fn(
        ctx: *mut c_void,
        obj: u64,
        op: u32,
        req: *const HephMsg,
        reply: *mut HephMsg,
    ) -> i32,
    pub start: unsafe extern "C" fn(
        ctx: *mut c_void,
        obj: u64,
        op: u32,
        req: *const HephMsg,
    ) -> HephFuture,
    pub release: unsafe extern "C" fn(ctx: *mut c_void, obj: u64),
}

/// The exported entry, `heph_plugin_connect`.
pub type HephPluginConnect = unsafe extern "C" fn(
    hello: *const HephMsg,
    host: HephPort,
    reply: *mut HephMsg,
    plugin: *mut HephPort,
) -> i32;

pub const HEPH_PENDING: i32 = -1;
pub const HEPH_OK: i32 = 0;
pub const HEPH_ERR: i32 = 1;
pub const HEPH_NO_SUCH_OP: i32 = 2;
pub const HEPH_BAD_OBJECT: i32 = 3;
pub const HEPH_GONE: i32 = 4;

/// Reads one member of a peer's table, like the header's `HEPH_HAS` and the
/// read it guards: `Some` only when the table's `size` covers the member whole.
/// Only that member is read, through a raw pointer; a reference to the whole
/// table would let rustc load a slot before the test of `size`.
///
/// Call it inside `unsafe`: `$vt` must point at a live table whose first word
/// is its `size` (rule "Growth"). An added member is an `Option`, whose `None`
/// is the header's NULL.
#[macro_export]
macro_rules! capi_member {
    ($table:ty, $vt:expr, $member:ident) => {{
        let vt: *const $table = $vt;
        let end = ::core::mem::offset_of!($table, $member)
            + $crate::capi_member!(@size $table, $member);
        if vt.cast::<usize>().read() >= end {
            Some((&raw const (*vt).$member).read())
        } else {
            None
        }
    }};
    (@size $table:ty, $member:ident) => {{
        const fn size_of_member<T, M>(_: fn(*const T) -> *const M) -> usize {
            ::core::mem::size_of::<M>()
        }
        // Never called: it only names the member's type.
        size_of_member::<$table, _>(|t| &raw const (*t).$member)
    }};
}
