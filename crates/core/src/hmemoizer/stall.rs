//! `tokio::time::timeout` without the reactor. It is the clock of the opt-in
//! stall detector (`HEPH_MEMOIZER_STALL_SECS`).
//!
//! Why not `tokio::time`: a cell can be joined from both runtimes of the plugin
//! seam, so the joiner that runs this check may be on a runtime with another
//! reactor. An in-process harness may drive futures with no reactor at all.
//! There, a tokio timer panics, and a debug tool must not abort the workload it
//! diagnoses. A 250 ms ticker thread costs less, because it starts only when
//! someone debugs a hang. A reactor requirement that aborted such a workload:
//! https://github.com/hephbuild/heph/pull/182
//!
//! Each poll checks a plain `Instant` deadline. The ticker thread makes sure
//! that those polls happen even when the inner future never wakes, which is the
//! stalled case. Nothing here is a timer.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, Once};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

/// How often a waiter of [`timeout_without_reactor`] is woken again, so that it
/// checks its own deadline.
const STALL_TICK: Duration = Duration::from_millis(250);

/// Waiters to wake on the next tick. Each tick drains it.
static STALL_PENDING: Mutex<Vec<Waker>> = Mutex::new(Vec::new());
static STALL_THREAD: Once = Once::new();

fn stall_pending() -> MutexGuard<'static, Vec<Waker>> {
    STALL_PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Wake `waker` within [`STALL_TICK`]. The ticker starts on first use, so a
/// process that never enables the stall check has no such thread.
fn stall_backstop(waker: Waker) {
    STALL_THREAD.call_once(|| {
        thread::Builder::new()
            .name("heph-memoizer-stall".to_string())
            .spawn(|| {
                loop {
                    thread::sleep(STALL_TICK);
                    for waker in std::mem::take(&mut *stall_pending()) {
                        waker.wake();
                    }
                }
            })
            // As in the sandbox cleaner: a process that cannot spawn this
            // thread has nothing to fall back to.
            .expect("spawn heph memoizer stall thread");
    });
    stall_pending().push(waker);
}

/// `Err(())` means the deadline passed.
pub(crate) fn timeout_without_reactor<F: Future + Unpin>(
    limit: Duration,
    inner: F,
) -> TimeoutWithoutReactor<F> {
    TimeoutWithoutReactor {
        inner,
        deadline: Instant::now() + limit,
    }
}

pub(crate) struct TimeoutWithoutReactor<F> {
    inner: F,
    deadline: Instant,
}

impl<F: Future + Unpin> Future for TimeoutWithoutReactor<F> {
    type Output = Result<F::Output, ()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Poll::Ready(v) = Pin::new(&mut this.inner).poll(cx) {
            return Poll::Ready(Ok(v));
        }
        if Instant::now() >= this.deadline {
            return Poll::Ready(Err(()));
        }
        stall_backstop(cx.waker().clone());
        Poll::Pending
    }
}
