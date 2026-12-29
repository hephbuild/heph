//! What this side asks of the other.

use super::{Shared, Wait};
use crate::frame::{Ask, Frame};
use plugin_abi::link::Payload;
use plugin_abi::link::wire::{LinkFuture, RawFuture, RawReply, Status, Transport};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;

const TOO_MUCH: &str = "a message is larger than the frames of a plugin pipe may be";

pub(super) struct Port(pub(super) Arc<Shared>);

impl Transport for Port {
    fn call(&self, obj: u64, op: u32, data: &[u8], objs: &[u64]) -> RawReply {
        // The reader would wait for a reply that only it can read.
        let reading = self.0.lock().reader == Some(thread::current().id());
        if reading {
            self.0.unsent(objs);
            return RawReply::broken(
                "not sent: it was called from inside something that the other side called, or \
                 from a waker",
            );
        }
        wait(self.ask(Frame::Call, obj, op, data, objs))
    }

    /// One that is too large goes nowhere, and nobody is told: so it is with
    /// every one-way op that fails.
    fn notify(&self, obj: u64, op: u32, data: &[u8]) {
        if self.0.too_much(data, &[]) {
            return;
        }
        let data = data.to_vec().into();
        self.0.lock().asked = true;
        self.0.send(Frame::Notify { obj, op, data });
    }

    fn start(&self, obj: u64, op: u32, data: &[u8], objs: &[u64]) -> RawFuture {
        RawFuture::new(self.ask(Frame::Start, obj, op, data, objs))
    }

    fn release(&self, obj: u64) {
        self.0.send(Frame::Release { obj });
    }

    fn close(&self) {
        let mut state = self.0.lock();
        if state.serving {
            state.close_after = true;
            return;
        }
        state.close();
        drop(state);
        self.0.to_write.notify_one();
    }
}

impl Port {
    fn ask(
        &self,
        frame: fn(Ask<Payload>) -> Frame<Payload>,
        obj: u64,
        op: u32,
        data: &[u8],
        objs: &[u64],
    ) -> PipeFuture {
        let shared = &self.0;
        if shared.too_much(data, objs) {
            shared.unsent(objs);
            return PipeFuture::over(shared, shared.conn.error(TOO_MUCH));
        }
        let mut ask = Ask {
            id: 0,
            obj,
            op,
            refs: objs.to_vec(),
            data: data.to_vec().into(),
        };
        let mut state = shared.lock();
        if state.sealed {
            // The references are void with the connection.
            return PipeFuture::over(shared, RawReply::status(Status::GONE));
        }
        state.last_id += 1;
        let id = state.last_id;
        state.waiting.insert(id, Wait::default());
        state.asked = true;
        ask.id = id;
        // Refused only by a side that is deaf. Its stream ends, and that is the
        // answer.
        let left = state.push(frame(ask));
        drop(state);
        drop(left);
        shared.to_write.notify_one();
        PipeFuture {
            shared: shared.clone(),
            state: Asked::Open(id),
        }
    }
}

struct PipeFuture {
    shared: Arc<Shared>,
    state: Asked,
}

enum Asked {
    Open(u64),
    /// It never reached the other side.
    Over(RawReply),
    Done,
}

impl PipeFuture {
    fn over(shared: &Arc<Shared>, reply: RawReply) -> Self {
        Self {
            shared: shared.clone(),
            state: Asked::Over(reply),
        }
    }
}

impl LinkFuture for PipeFuture {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<RawReply> {
        let Asked::Open(id) = self.state else {
            return Poll::Ready(match std::mem::replace(&mut self.state, Asked::Done) {
                Asked::Over(reply) => reply,
                _ => RawReply::status(Status::GONE),
            });
        };
        let waker = cx.waker().clone();
        let mut state = self.shared.lock();
        let reply = match state.waiting.get_mut(&id) {
            Some(wait) => match wait.reply.take() {
                None => {
                    let old = wait.waker.replace(waker);
                    drop(state);
                    drop(old);
                    return Poll::Pending;
                }
                Some(reply) => {
                    state.waiting.remove(&id);
                    reply
                }
            },
            // The end of the connection took it out.
            None => RawReply::status(Status::GONE),
        };
        drop(state);
        self.state = Asked::Done;
        Poll::Ready(reply)
    }

    fn cancel(&mut self, why: &[u8]) {
        let Asked::Open(id) = self.state else { return };
        // The wish counts for more than its reason.
        let why = match self.shared.too_much(why, &[]) {
            true => Payload::default(),
            false => why.to_vec().into(),
        };
        self.shared.send(Frame::Cancel { id, why });
    }
}

impl Drop for PipeFuture {
    fn drop(&mut self) {
        let Asked::Open(id) = self.state else { return };
        let mut state = self.shared.lock();
        let Some(wait) = state.waiting.get_mut(&id) else {
            return;
        };
        let waker = wait.waker.take();
        let reply = wait.reply.take();
        if reply.is_some() {
            state.waiting.remove(&id);
        } else {
            wait.dropped = true;
            // A frame without a payload.
            drop(state.push(Frame::Drop { id }));
        }
        drop(state);
        self.shared.to_write.notify_one();
        drop(waker);
        if let Some(reply) = reply {
            self.shared.discard(reply.objs);
        }
    }
}

/// Wakes a thread that waits for a `CALL`. Not `thread::park`: its token belongs
/// to whoever polls the future that this call is made in.
#[derive(Default)]
struct Signal {
    set: Mutex<bool>,
    changed: Condvar,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        *self.set.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_one();
    }
}

fn wait(mut future: PipeFuture) -> RawReply {
    let signal = Arc::new(Signal::default());
    let waker = Waker::from(signal.clone());
    loop {
        if let Poll::Ready(reply) = future.poll(&mut Context::from_waker(&waker)) {
            return reply;
        }
        let set = signal.set.lock().unwrap_or_else(PoisonError::into_inner);
        let mut set = signal
            .changed
            .wait_while(set, |set| !*set)
            .unwrap_or_else(PoisonError::into_inner);
        *set = false;
    }
}
