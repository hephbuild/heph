//! What the plugin says of itself in its hello, for a test to change: a plugin that was built with
//! less, or later, or that needs more.

use plugin_abi::agree::Hello;
use plugin_abi::limits::DIGEST_BYTES;
use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};

thread_local! {
    /// The plugin says its hello on the thread that loads it, so tests of one process don't meet.
    /// Its `build` has a thread of its own, and must not read this.
    static EDITS: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Plugins that this thread loads from now on say `edits`, with one comma between them: `-name` for a
/// feature that this one does not have, `+name` for one that it has, `!name` for one that it needs of
/// heph, `newer` for one protocol number more, which no heph has, `older` for none but the first, and
/// `max=2` for none above 2. Nothing: what is true.
///
/// # Safety
/// `edits` is `len` bytes of UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn host_fixture_says(edits: *const u8, len: usize) {
    // SAFETY: the caller's promise.
    let edits = unsafe { std::slice::from_raw_parts(edits, len) };
    EDITS.set(String::from_utf8_lossy(edits).into_owned());
}

/// How often somebody has connected to this library.
static CONNECTS: AtomicUsize = AtomicUsize::new(0);

#[unsafe(no_mangle)]
pub extern "C" fn host_fixture_connects() -> usize {
    CONNECTS.load(Ordering::Relaxed)
}

/// Whoever connects is answered with a hello, so this is called at each.
pub(super) fn edit(hello: &mut Hello) {
    CONNECTS.fetch_add(1, Ordering::Relaxed);
    EDITS.with_borrow(|edits| {
        for edit in edits.split(',').filter(|edit| !edit.is_empty()) {
            if let Some(name) = edit.strip_prefix('-') {
                hello.provides.retain(|provided| provided != name);
            } else if let Some(name) = edit.strip_prefix('+') {
                hello.provides.push(name.to_owned());
            } else if let Some(name) = edit.strip_prefix('!') {
                hello.needs.push(name.to_owned());
            } else if edit == "older" {
                hello.max = hello.min;
                hello.digests.truncate(DIGEST_BYTES);
            } else if let Some(max) = edit.strip_prefix("max=") {
                hello.max = max.parse().expect("a protocol number");
                let numbers = (hello.max - hello.min + 1) as usize;
                hello.digests.truncate(numbers * DIGEST_BYTES);
            } else {
                assert_eq!(edit, "newer", "no such edit");
                hello.max += 1;
                hello.digests.extend([0xab; DIGEST_BYTES]);
            }
        }
    });
}
