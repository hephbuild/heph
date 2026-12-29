//! `heph_plugin_2.h` in Rust. What cannot grow is taken from the first header's
//! `raw.rs`; the definitions below hide its tables and handles.
//! `capi::header_tests::grown_rust_matches_the_grown_header` compares the two.

#[path = "../../../../crates/plugin-abi/src/capi/raw.rs"]
mod first;

use core::ffi::c_void;
pub use first::*;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HephWaker {
    pub data: *const c_void,
    pub vt: *const HephWakerVt,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HephFuture {
    pub data: *mut c_void,
    pub vt: *const HephFutureVt,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HephPort {
    pub ctx: *mut c_void,
    pub vt: *const HephPortVt,
}

#[repr(C)]
#[derive(Debug)]
pub struct HephWakerVt {
    pub size: usize,
    pub clone: unsafe extern "C" fn(data: *const c_void) -> HephWaker,
    pub wake: unsafe extern "C" fn(data: *const c_void),
    pub wake_by_ref: unsafe extern "C" fn(data: *const c_void),
    pub drop: unsafe extern "C" fn(data: *const c_void),
    pub wake_many: Option<unsafe extern "C" fn(data: *const c_void, n: u32)>,
}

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
    pub progress: Option<unsafe extern "C" fn(data: *mut c_void) -> i32>,
}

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
    pub fd: Option<unsafe extern "C" fn(ctx: *mut c_void, obj: u64) -> i32>,
}

pub type HephPluginConnect = unsafe extern "C" fn(
    hello: *const HephMsg,
    host: HephPort,
    reply: *mut HephMsg,
    plugin: *mut HephPort,
) -> i32;
