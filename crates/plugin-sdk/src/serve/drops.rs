//! Where the `Drop`s of an author's code run: each on a thread of its own.
//!
//! heph lets go of a component or an open cache inside its `release`, where nothing may wait, and an
//! author's `Drop` may: for a flush, or for an answer of heph's. So nobody waits for one but the end of
//! heph's process, which has each that has begun come to its end first: it may be writing the
//! plugin's last data. By then heph has mostly closed the connection, and what such a `Drop` logs or
//! asks finds nobody.

use super::runtime::Component;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::sync::{Condvar, Mutex, MutexGuard, Once, PoisonError};
use std::time::Duration;

/// How long the end of heph's process waits for all that this library has begun. Each library waits for
/// its own, one after the other: three plugins that are stuck take 30 seconds. heph gives exec runners as
/// long to shut down.
const EXIT_LIMIT: Duration = Duration::from_secs(10);

/// What the author's code made. Its drop never runs on the thread that drops this.
pub(super) struct Held<T: Send + 'static> {
    /// `None` only while this is dropped.
    it: Option<T>,
    of: Component,
    op: &'static str,
}

impl<T: Send + 'static> Held<T> {
    /// `op` is what the drop is called in a panic's message.
    pub(super) fn new(of: &Component, op: &'static str, it: T) -> Self {
        let (it, of) = (Some(it), of.clone());
        Self { it, of, op }
    }

    /// Drops it here, on a thread of the plugin's that may wait.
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
        // A thread that does not start drops its closure here, and this not with it.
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

/// One of them.
struct Running;

impl Running {
    fn begin() -> Self {
        static AT_EXIT: Once = Once::new();
        AT_EXIT.call_once(|| {
            // SAFETY: the function is of this library, which is never unloaded.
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

/// `exit` runs it, on a thread that has nothing else to do for heph any more.
extern "C" fn wait_at_exit() {
    // Whether the time was up, there is nobody left to tell.
    drop(ENDED.wait_timeout_while(running(), EXIT_LIMIT, |running| *running > 0));
}
