//! Memory that ends where nothing can be read, for the tables of the growth
//! tests: a reader that goes past a table's `size` dies.

use std::ffi::c_void;

unsafe extern "C" {
    fn mmap(at: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn mprotect(at: *mut c_void, len: usize, prot: i32) -> i32;
}

/// Puts `table` right before an unreadable page.
pub fn place<T>(table: T) -> *const T {
    let page = 65536; // a multiple of every page size heph runs on
    let anon = if cfg!(target_os = "macos") {
        0x1000
    } else {
        0x20
    };
    // SAFETY: a fresh private mapping of two pages; the second is then closed,
    // and `table` ends where it begins.
    unsafe {
        let base = mmap(std::ptr::null_mut(), 2 * page, 3, 2 | anon, -1, 0);
        assert_ne!(base as isize, -1);
        assert_eq!(mprotect(base.byte_add(page), page, 0), 0);
        let at = base.byte_add(page - size_of::<T>()).cast::<T>();
        at.write(table);
        at
    }
}
