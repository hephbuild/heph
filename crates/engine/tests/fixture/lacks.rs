//! A library that says that it was built without a feature.

use std::sync::{Mutex, PoisonError};

/// The feature that the plugin leaves out of its hello, as one does that was built without it. A test
/// has a copy of the library, and so a `LACKS`, of its own.
static LACKS: Mutex<String> = Mutex::new(String::new());

pub(crate) fn left_out_of(provides: &mut Vec<String>) {
    let lacks = LACKS.lock().unwrap_or_else(PoisonError::into_inner);
    provides.retain(|name| *name != *lacks);
}

/// The plugins that heph starts from now on lack `feature`. Nothing: they have all.
///
/// # Safety
/// `feature` is `len` bytes of UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fixture_lacks(feature: *const u8, len: usize) {
    // SAFETY: the caller's promise.
    let feature = unsafe { std::slice::from_raw_parts(feature, len) };
    let feature = String::from_utf8_lossy(feature).into_owned();
    *LACKS.lock().unwrap_or_else(PoisonError::into_inner) = feature;
}
