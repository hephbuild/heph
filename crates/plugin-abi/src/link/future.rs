//! Futures, from both ends: [`ReplyFuture`] is what a caller polls,
//! [`ServedFuture`](super::wire::ServedFuture) what a link polls for its peer.

use super::wire::RawReply;
use super::{Conn, Failure, Message, Outcome, Refusal, Scope, Status, Use, guarded};
use crate::capi::ForeignFuture;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

/// The reply of a [`start`](super::Peer::start). Dropping it abandons the op:
/// it stops as soon as it can, and nobody learns the result.
///
/// It keeps the object it was started on alive by itself, so the reference may
/// be dropped while it runs. It also keeps the connection open: a close that was
/// asked for takes effect once every one of these is dropped or answered.
#[must_use = "dropping it abandons the op"]
pub struct ReplyFuture {
    state: Reply,
}

enum Reply {
    // `raw` is dropped before `used`: the peer's future ends before the use of
    // its port does.
    Running {
        raw: ForeignFuture,
        used: Use,
    },
    /// It never reached the other side.
    Failed(Failure),
    Done,
}

impl ReplyFuture {
    pub(super) fn running(raw: ForeignFuture, used: Use) -> Self {
        Self {
            state: Reply::Running { raw, used },
        }
    }

    pub(crate) fn failed(failure: Failure) -> Self {
        Self {
            state: Reply::Failed(failure),
        }
    }

    /// Asks the op to stop, and says why in a protocol message. It may be
    /// called before the first poll, and again. The op still answers, once it
    /// has stopped, so await the future afterwards. Do so at once: the other
    /// side owes no wake for what it did inside `cancel`.
    ///
    /// ```ignore
    /// tokio::select! {
    ///     reply = &mut future => reply,
    ///     why = stop => { future.cancel(&why); future.await }
    /// }
    /// ```
    pub fn cancel(&mut self, why: &[u8]) {
        if let Reply::Running { raw, used } = &mut self.state {
            Scope::assert_may_call(used.conn);
            raw.cancel(why);
        }
    }
}

impl Future for ReplyFuture {
    type Output = Result<Message, Failure>;

    /// Polled again after its answer, it says [`Failure::Gone`].
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let answer = match &mut self.state {
            Reply::Running { raw, used } => {
                Scope::assert_may_call(used.conn);
                match raw.poll(cx, used.conn) {
                    Poll::Ready(reply) => Some(used.conn.receive(reply)),
                    Poll::Pending => return Poll::Pending,
                }
            }
            Reply::Failed(_) | Reply::Done => None,
        };
        // After a non-pending poll only `drop` may be called, and there is no
        // reason to delay it. So the peer's future is dropped here.
        let state = std::mem::replace(&mut self.state, Reply::Done);
        Poll::Ready(match (answer, state) {
            (Some(answer), _) => answer,
            (None, Reply::Failed(failure)) => Err(failure),
            (None, _) => Err(Failure::Gone),
        })
    }
}

impl std::fmt::Debug for ReplyFuture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplyFuture").finish_non_exhaustive()
    }
}

/// What [`Object::start`](super::Object::start) gives back.
pub enum Started {
    /// Done already.
    Ready(Outcome),
    Future(Pin<Box<dyn Future<Output = Outcome> + Send>>),
}

impl Started {
    pub fn future(future: impl Future<Output = Outcome> + Send + 'static) -> Self {
        Self::Future(Box::pin(future))
    }
}

impl std::fmt::Debug for Started {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready(outcome) => f.debug_tuple("Ready").field(outcome).finish(),
            Self::Future(_) => f.write_str("Future"),
        }
    }
}

/// Tells a served future that its caller asked it to stop. A clone is the same
/// signal.
#[derive(Clone, Default)]
pub struct Cancel(Arc<Mutex<CancelState>>);

#[derive(Default)]
struct CancelState {
    why: Option<Arc<[u8]>>,
    next: u64,
    waiting: Vec<(u64, Waker)>,
}

impl Cancel {
    fn lock(&self) -> MutexGuard<'_, CancelState> {
        // No foreign code runs under this lock, so a poisoned one still holds a
        // valid state.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The protocol message of the newest `cancel`, if there was one.
    pub fn why(&self) -> Option<Arc<[u8]>> {
        self.lock().why.clone()
    }

    /// Resolves with the caller's reason once the caller has cancelled. If the
    /// caller does not cancel, it never resolves.
    pub fn cancelled(&self) -> Cancelled {
        Cancelled {
            cancel: self.clone(),
            waiting: None,
        }
    }

    fn set(&self, why: &[u8]) {
        let why = Arc::from(why);
        let waiting = {
            let mut state = self.lock();
            state.why = Some(why);
            std::mem::take(&mut state.waiting)
        };
        for (_, waker) in waiting {
            waker.wake();
        }
    }
}

impl std::fmt::Debug for Cancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cancel")
            .field("cancelled", &self.lock().why.is_some())
            .finish()
    }
}

/// See [`Cancel::cancelled`].
#[derive(Debug)]
pub struct Cancelled {
    cancel: Cancel,
    waiting: Option<u64>,
}

impl Future for Cancelled {
    type Output = Arc<[u8]>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let new = cx.waker().clone();
        let mut state = self.cancel.lock();
        if let Some(why) = state.why.clone() {
            drop(state);
            return Poll::Ready(why);
        }
        let id = self.waiting.unwrap_or_else(|| {
            state.next += 1;
            state.next
        });
        let old = match state.waiting.iter_mut().find(|(at, _)| *at == id) {
            Some((_, waker)) => Some(std::mem::replace(waker, new)),
            None => {
                state.waiting.push((id, new));
                None
            }
        };
        drop(state);
        drop(old);
        self.waiting = Some(id);
        Poll::Pending
    }
}

impl Drop for Cancelled {
    fn drop(&mut self) {
        if let Some(id) = self.waiting {
            let mut state = self.cancel.lock();
            let at = state.waiting.iter().position(|(at, _)| *at == id);
            let old = at.map(|at| state.waiting.swap_remove(at));
            drop(state);
            drop(old);
        }
    }
}

/// A future this side runs for its peer. The link may call its methods from any
/// thread, but only one at a time, which `&mut self` ensures.
pub struct ServedFuture {
    conn: &'static Conn,
    /// `None` once it has answered.
    work: Option<Started>,
    cancel: Option<Cancel>,
    /// Its place among the connection's pending futures.
    parked: Option<u64>,
}

impl ServedFuture {
    pub(super) fn new(conn: &'static Conn, work: Started, cancel: Option<Cancel>) -> Self {
        Self {
            conn,
            work: Some(work),
            cancel,
            parked: None,
        }
    }

    /// Runs it. After a reply only `drop` may follow; another poll is answered
    /// with `HEPH_GONE`.
    ///
    /// The close of the connection also wakes a pending future, whatever the
    /// future itself waits for.
    pub fn poll(&mut self, waker: &Waker) -> Poll<RawReply> {
        let _scope = Scope::Poll.enter(self.conn);
        let done = match guarded(|| self.step(waker)) {
            Ok(Poll::Pending) => return Poll::Pending,
            Ok(Poll::Ready(reply)) => reply,
            Err(panic) => self.conn.error(&panic),
        };
        self.end();
        Poll::Ready(done)
    }

    fn step(&mut self, waker: &Waker) -> Poll<RawReply> {
        let gone = Poll::Ready(RawReply::status(Status::GONE));
        if self.conn.table.is_closed() {
            return gone;
        }
        // The future stays where it is while it runs: `end` drops it, so a
        // panic in its drop cannot meet one in its poll and abort the process.
        let outcome = match self.work.take_if(|work| matches!(work, Started::Ready(_))) {
            Some(Started::Ready(outcome)) => outcome,
            _ => {
                let Some(Started::Future(future)) = &mut self.work else {
                    return gone;
                };
                let polled = future.as_mut().poll(&mut Context::from_waker(waker));
                let Poll::Ready(outcome) = polled else {
                    // `park` checks for a close under the lock that a close
                    // takes. So either `park` sees the close, or the close
                    // sees this future and wakes it.
                    let parked = self.conn.table.park(&mut self.parked, waker.clone());
                    return if parked.is_ok() { Poll::Pending } else { gone };
                };
                outcome
            }
        };
        // The reply's references pass to the caller only here, because `poll`
        // returns this reply.
        Poll::Ready(self.conn.answer(outcome))
    }

    /// Drops what is left. A panic in a drop is discarded, because there is
    /// nobody left to report it to.
    fn end(&mut self) {
        if self.work.is_none() && self.cancel.is_none() && self.parked.is_none() {
            return;
        }
        let _scope = Scope::Short.enter(self.conn);
        let (work, cancel) = (self.work.take(), self.cancel.take());
        drop(guarded(|| drop((work, cancel))));
        let (conn, parked) = (self.conn, self.parked.take());
        drop(guarded(|| conn.table.unpark(parked)));
    }

    /// Passes the caller's wish to stop to whoever holds the [`Cancel`].
    pub fn cancel(&mut self, why: &[u8]) {
        let _scope = Scope::Short.enter(self.conn);
        if let Some(cancel) = &self.cancel {
            // A panic in a waker is discarded: that waker has had its wake.
            drop(guarded(|| cancel.set(why)));
        }
    }
}

impl Drop for ServedFuture {
    fn drop(&mut self) {
        self.end();
    }
}

impl std::fmt::Debug for ServedFuture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServedFuture").finish_non_exhaustive()
    }
}

impl From<Refusal> for Started {
    fn from(refusal: Refusal) -> Self {
        Self::Ready(Err(refusal))
    }
}
