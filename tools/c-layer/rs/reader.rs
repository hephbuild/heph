//! Reads the tables of an old and of a grown peer, each followed by memory that
//! cannot be read. `capi::grown_rust_reader_when_optimised` builds this with
//! `rustc -O1` to `-O3` and runs it.
//!
//! Through a reference to the whole table, rustc may load the added slot before
//! `size` is tested, and die here. The header's rules forbid it for that reason.

#[path = "../../../crates/plugin-abi/src/capi/raw.rs"]
mod raw;

mod guard;

use guard::place;
use raw::{HephFuture, HephMsg, HephPortVt};
use std::ffi::c_void;
use std::hint::black_box;

/// `heph_port_vt` as `heph_plugin_2.h` has it.
#[repr(C)]
struct Grown {
    first: HephPortVt,
    fd: Option<unsafe extern "C" fn(ctx: *mut c_void, obj: u64) -> i32>,
}

unsafe extern "C" fn call(
    _: *mut c_void,
    _: u64,
    _: u32,
    _: *const HephMsg,
    _: *mut HephMsg,
) -> i32 {
    7
}
unsafe extern "C" fn start(_: *mut c_void, _: u64, _: u32, _: *const HephMsg) -> HephFuture {
    HephFuture {
        data: std::ptr::null_mut(),
        vt: std::ptr::null(),
    }
}
unsafe extern "C" fn release(_: *mut c_void, _: u64) {}
unsafe extern "C" fn fd(_: *mut c_void, obj: u64) -> i32 {
    obj as i32
}

fn first(size: usize) -> HephPortVt {
    HephPortVt {
        size,
        call,
        start,
        release,
    }
}

/// A side built with the grown header looks for `fd`.
#[inline(never)]
fn descriptor(vt: *const HephPortVt) -> Option<i32> {
    // SAFETY: `vt` is a live table that starts with its size.
    unsafe {
        let f = capi_member!(Grown, vt.cast::<Grown>(), fd).flatten()?;
        Some(f(std::ptr::null_mut(), 57))
    }
}

/// A side built with the first header calls whatever it was given.
#[inline(never)]
fn first_version(vt: *const HephPortVt) -> Option<i32> {
    // SAFETY: as in `descriptor`.
    unsafe {
        let f = capi_member!(HephPortVt, vt, call)?;
        Some(f(std::ptr::null_mut(), 0, 0, &HephMsg::EMPTY, &mut {
            HephMsg::EMPTY
        }))
    }
}

fn main() {
    let old = place(first(size_of::<HephPortVt>()));
    let grown = place(Grown {
        first: first(size_of::<Grown>()),
        fd: Some(fd),
    })
    .cast();
    let absent = place(Grown {
        first: first(size_of::<Grown>()),
        fd: None,
    })
    .cast();
    // Covers no function at all.
    let short = place([size_of::<usize>()]).cast();
    assert_eq!(descriptor(black_box(old)), None, "an old table has no fd");
    assert_eq!(descriptor(black_box(grown)), Some(57), "a grown one has");
    assert_eq!(descriptor(black_box(absent)), None, "NULL means absent");
    for vt in [old, grown, absent] {
        assert_eq!(first_version(black_box(vt)), Some(7));
    }
    assert_eq!(first_version(black_box(short)), None, "a short table");
    println!("read 4 tables");
}
