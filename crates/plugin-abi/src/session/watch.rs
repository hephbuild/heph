//! For tests: which ops this side has seen crossing, and answers that it holds back.
//!
//! It is of the whole process, but a plugin's library has its own: what a test asks here is what heph
//! saw, and what a library holds back are the plugin's answers.

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// Waits for as long as the answer to the op with this id is held back.
pub type Hold = fn(op: u32) -> Pin<Box<dyn Future<Output = ()> + Send>>;

static HOLD: OnceLock<Hold> = OnceLock::new();

/// From now on this side answers no op that may wait before `hold` ends. The first one stays.
pub fn hold_answers(hold: Hold) {
    let _first = HOLD.get_or_init(|| hold);
}

pub(super) async fn hold(op: u32) {
    if let Some(hold) = HOLD.get() {
        hold(op).await;
    }
}

/// More than there are ids.
const IDS: usize = 256;

static CROSSED: [AtomicBool; IDS] = [const { AtomicBool::new(false) }; IDS];

/// Whether this side sent the op with this id and could read what it was answered, or was sent it and
/// served it without an error. Of a one-way op that is sent, nobody learns more than that it left.
pub fn crossed(op: u32) -> bool {
    at(op).is_some_and(|crossed| crossed.load(Ordering::Relaxed))
}

pub(super) fn cross(op: u32) {
    if let Some(crossed) = at(op) {
        crossed.store(true, Ordering::Relaxed);
    }
}

fn at(op: u32) -> Option<&'static AtomicBool> {
    CROSSED.get(usize::try_from(op).ok()?)
}
