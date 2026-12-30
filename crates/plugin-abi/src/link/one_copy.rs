//! Whether a plugin and heph are one copy of the code.
//!
//! A plugin's library has statics of its own: its log subscriber, its process tracker, its list of
//! runner hosts. What a plugin puts there leads to heph. In a test that links the plugin, they are
//! heph's too, and what leads to heph would lead back to the plugin, for ever.

use std::sync::atomic::{AtomicBool, Ordering};

static ONE_COPY: AtomicBool = AtomicBool::new(false);

/// Whether this copy of the crate is heph's as well as a plugin's. Never in a library.
pub fn one_copy() -> bool {
    ONE_COPY.load(Ordering::Acquire)
}

/// From now on [`one_copy`]: heph is about to connect to a plugin that is linked in.
#[cfg(feature = "test-support")]
pub fn set_one_copy() {
    ONE_COPY.store(true, Ordering::Release);
}
