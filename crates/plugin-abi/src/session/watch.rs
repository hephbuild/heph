//! For tests: records which ops crossed on this side, and can hold back this side's answers.
//!
//! The state is global to the process, but a plugin's library has its own copy. So a test that asks
//! here learns what heph saw, and a library that holds answers back holds back the plugin's answers.

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// Waits for as long as the answer to the op with this id is held back.
pub type Hold = fn(op: u32) -> Pin<Box<dyn Future<Output = ()> + Send>>;

static HOLD: OnceLock<Hold> = OnceLock::new();

/// After this call, every answer to a started op waits until `hold` ends. Only the first call sets
/// `hold`, and later calls do nothing.
pub fn hold_answers(hold: Hold) {
    let _first = HOLD.get_or_init(|| hold);
}

pub(super) async fn hold(op: u32) {
    if let Some(hold) = HOLD.get() {
        hold(op).await;
    }
}

/// This is more than the number of op ids.
const IDS: usize = 256;

static CROSSED: [AtomicBool; IDS] = [const { AtomicBool::new(false) }; IDS];

/// Whether the op with this id crossed. It did if this side sent the op and could read the answer, or
/// received the op and served it without an error. A one-way op that this side sent counts once it
/// has left, because nothing tells more about it.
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
