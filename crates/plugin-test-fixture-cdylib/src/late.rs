//! Holds the plugin's answers back until the test releases them. With this,
//! `tests/conformance/late.rs` of `plugin-test-fixture` shows that heph does other work while it waits.

use futures::channel::oneshot;
use plugin_abi::session::watch::hold_answers;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// Called for each answer that is held back, with the id of its op and a number that is unique to the
/// answer.
type Held = extern "C" fn(op: u32, answer: u64);

static HELD: OnceLock<Held> = OnceLock::new();

type Answers = HashMap<u64, oneshot::Sender<()>>;

fn answers() -> MutexGuard<'static, Answers> {
    static ANSWERS: OnceLock<Mutex<Answers>> = OnceLock::new();
    let answers = ANSWERS.get_or_init(Mutex::default);
    answers.lock().unwrap_or_else(PoisonError::into_inner)
}

/// After this call, each answer to a started op waits for `fixture_lets_go`. `held` may call
/// `fixture_lets_go` itself.
#[unsafe(no_mangle)]
pub extern "C" fn fixture_holds_answers(held: Held) {
    if HELD.set(held).is_ok() {
        hold_answers(|op| Box::pin(wait(op)));
    }
}

async fn wait(op: u32) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(held) = HELD.get() else {
        return;
    };
    let answer = NEXT.fetch_add(1, Ordering::Relaxed);
    let (lets_go, goes) = oneshot::channel();
    answers().insert(answer, lets_go);
    held(op, answer);
    let _it_goes = goes.await;
}

/// Sends the answer with this number to heph. Does nothing if the answer was dropped in the meantime.
#[unsafe(no_mangle)]
pub extern "C" fn fixture_lets_go(answer: u64) {
    let answer = answers().remove(&answer);
    if let Some(lets_go) = answer {
        let _dropped = lets_go.send(());
    }
}
