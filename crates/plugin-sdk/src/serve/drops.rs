//! Runs each `Drop` of an author's code on a thread of its own.
//!
//! heph drops a component or an open cache inside its `release`, where nothing may wait. An author's
//! `Drop` may wait, for a flush or for an answer from heph. So nothing waits for a `Drop` until heph's
//! process exits. The exit waits for each `Drop` that has begun, because it may be writing the
//! plugin's last data. By then heph has usually closed the connection, so what such a `Drop` logs or
//! asks is lost.

use super::runtime::Component;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::sync::{Condvar, Mutex, MutexGuard, Once, PoisonError};
use std::time::Duration;

/// How long the exit of heph's process waits for all the drops that this library has begun. Each
/// library waits for its own, one after the other, so three stuck plugins take 30 seconds. heph gives
/// exec runners the same time to shut down.
const EXIT_LIMIT: Duration = Duration::from_secs(10);

/// Holds a value that the author's code made. When this is dropped, the drop of that value runs on
/// another thread.
pub(super) struct Held<T: Send + 'static> {
    /// `None` only while this is dropped.
    it: Option<T>,
    of: Component,
    op: &'static str,
}

impl<T: Send + 'static> Held<T> {
    /// `op` is the name of the drop in the message of a panic.
    pub(super) fn new(of: &Component, op: &'static str, it: T) -> Self {
        let (it, of) = (Some(it), of.clone());
        Self { it, of, op }
    }

    /// Drops the value on the calling thread, which must be a thread of the plugin that may wait.
    pub(super) fn drop_here(mut self) {
        drop(self.it.take());
    }
}

#[expect(clippy::expect_used, reason = "only a drop takes it, and has `self`")]
impl<T: Send + 'static> Deref for Held<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.it.as_ref().expect("it is there until the drop")
    }
}

#[expect(clippy::expect_used, reason = "only a drop takes it, and has `self`")]
impl<T: Send + 'static> DerefMut for Held<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.it.as_mut().expect("it is there until the drop")
    }
}

impl<T: Send + 'static> Drop for Held<T> {
    fn drop(&mut self) {
        let Some(it) = self.it.take() else {
            return;
        };
        let (of, op) = (self.of.clone(), self.op);
        // If the thread does not start, its closure is dropped on this thread. `ManuallyDrop` keeps the
        // author's `Drop` from running here then.
        let it = ManuallyDrop::new(it);
        let running = Running::begin();
        let named = std::thread::Builder::new().name("heph-plugin-drop".to_owned());
        let started = named.spawn(move || {
            let _running = running;
            of.let_go(op, ManuallyDrop::into_inner(it));
        });
        if let Err(error) = started {
            tracing::error!(
                %error,
                op,
                "no thread for the `Drop` of something of the plugin's: it does not run"
            );
        }
    }
}

/// How many drops have begun and not ended.
static RUNNING: Mutex<usize> = Mutex::new(0);
static ENDED: Condvar = Condvar::new();

fn running() -> MutexGuard<'static, usize> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts one drop in [`RUNNING`] while it exists.
struct Running;

impl Running {
    fn begin() -> Self {
        static AT_EXIT: Once = Once::new();
        AT_EXIT.call_once(|| {
            // SAFETY: the function is in this library, which is never unloaded.
            if unsafe { libc::atexit(wait_at_exit) } != 0 {
                tracing::error!("heph's end does not wait for the plugin's `Drop`s");
            }
        });
        *running() += 1;
        Self
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        *running() -= 1;
        ENDED.notify_all();
    }
}

/// `exit` calls this, on a thread that has no other work left for heph.
extern "C" fn wait_at_exit() {
    // Ignore whether the wait timed out: at exit, nothing is left to report it to.
    drop(ENDED.wait_timeout_while(running(), EXIT_LIMIT, |running| *running > 0));
}
