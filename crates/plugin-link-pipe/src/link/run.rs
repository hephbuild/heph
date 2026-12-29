//! The threads of an end.

use super::*;
use std::task::{Poll, Wake};

impl Shared {
    // ---- The writer.

    pub(super) fn spawn_writer(
        self: &Arc<Self>,
        to: impl Write + Send + 'static,
    ) -> io::Result<JoinHandle<()>> {
        let shared = self.clone();
        spawn("write", move || {
            // The stream is dropped with it, which is how the other side learns
            // of its end. It may be stuck in there until the other side reads, or
            // dies.
            if shared.write_all(to).is_err() {
                let mut state = shared.lock();
                state.deaf = true;
                let queue = std::mem::take(&mut state.queue);
                drop(state);
                drop(queue);
            }
        })
    }

    fn write_all(&self, to: impl Write) -> io::Result<()> {
        let mut to = io::BufWriter::new(to);
        let mut flushed = true;
        loop {
            let mut state = self.lock();
            let frame = loop {
                match state.queue.pop_front() {
                    None if flushed && state.sealed => return Ok(()),
                    None if flushed => {
                        state = self
                            .to_write
                            .wait(state)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    frame => break frame,
                }
            };
            drop(state);
            match &frame {
                Some(frame) => write(&mut to, frame)?,
                None => to.flush()?,
            }
            flushed = frame.is_none();
        }
    }

    // ---- The reader.

    /// Reads until the connection is over, and says why it is. The stream is
    /// dropped by then.
    pub(super) fn read(self: &Arc<Self>, mut from: impl Read) -> Ended {
        self.lock().reader = Some(thread::current().id());
        let mut last_id = 0;
        loop {
            let frame = frame::read(&mut from, &self.limits);
            // Here only heph's own close seals the queue. What came with it does
            // not matter any more, and neither does what comes now.
            if !self.lock().sealed {
                match frame
                    .map_err(Ended::from)
                    .and_then(|frame| self.take(frame, &mut last_id).map_err(Ended::Broken))
                {
                    Ok(false) => continue,
                    Ok(true) => return Ended::Closed,
                    Err(ended) if !self.lock().sealed => return ended,
                    Err(_) => {}
                }
            }
            // Whether it ends well or not, it is over then.
            drop(io::copy(&mut from, &mut io::sink()));
            return Ended::Closed;
        }
    }

    /// Does what a frame says. `true` is a close, and an error a frame that
    /// breaks the rules.
    fn take(self: &Arc<Self>, frame: Frame, last_id: &mut u64) -> Result<bool, String> {
        let name = frame.name();
        let end = self.conn.end();
        if end == End::Heph && !self.lock().asked {
            return Err(format!("a {name} frame came before heph's first call"));
        }
        match frame {
            Frame::Call(ask) => {
                next(last_id, ask.id)?;
                self.lock().serving = true;
                let reply = self.conn.serve_call(ask.obj, ask.op, &ask.data, &ask.refs);
                let reply = self.reply(ask.id, reply);
                let mut state = self.lock();
                let left = state.push(reply);
                state.serving = false;
                if std::mem::take(&mut state.close_after) {
                    state.close();
                }
                drop(state);
                drop(left);
                self.to_write.notify_one();
            }
            Frame::Notify { obj, op, data } => {
                let reply = self.conn.serve_call(obj, op, &data, &[]);
                self.unsent(&reply.objs);
            }
            Frame::Start(ask) => {
                next(last_id, ask.id)?;
                let started = self.conn.serve_start(ask.obj, ask.op, &ask.data, &ask.refs);
                match started {
                    Ok(future) => self.begin(ask.id, future),
                    Err(status) => self.send(self.reply(ask.id, RawReply::status(status))),
                }
            }
            Frame::Reply(reply) => self.answered(reply)?,
            Frame::Cancel { id, why } => {
                let mut state = self.lock();
                if let Some(task) = state.tasks.get_mut(&id) {
                    task.cancels.push(why);
                    self.want(&mut state, id);
                }
            }
            Frame::Drop { id } => {
                let mut state = self.lock();
                if let Some(task) = state.tasks.get_mut(&id) {
                    task.dropped = true;
                    self.want(&mut state, id);
                }
            }
            Frame::Release { obj: 0 } => return Err("a RELEASE frame names the root".to_string()),
            Frame::Release { obj } => self.conn.serve_release(obj),
            Frame::Close if end == End::Plugin => return Ok(true),
            Frame::Close | Frame::Hello(_) | Frame::Accept(_) | Frame::Refuse(_) => {
                return Err(format!("a {name} frame came where none may"));
            }
        }
        Ok(false)
    }

    fn answered(&self, reply: Reply<Vec<u8>>) -> Result<(), String> {
        let Reply {
            id,
            status,
            refs,
            data,
        } = reply;
        let mut state = self.lock();
        let open = state.waiting.get_mut(&id);
        let Some(wait) = open.filter(|wait| wait.reply.is_none()) else {
            return Err(format!("a REPLY frame has the id {id}, which is not open"));
        };
        if wait.dropped {
            state.waiting.remove(&id);
            drop(state);
            self.discard(refs);
        } else {
            wait.reply = Some(RawReply::new(Status(status), data.into(), refs));
            let waker = wait.waker.take();
            drop(state);
            wake(waker);
        }
        Ok(())
    }

    /// The frame of a reply. One that is too large becomes an error.
    fn reply(&self, id: u64, mut reply: RawReply) -> Frame<Payload> {
        if self.too_much(&reply.data, &reply.objs) {
            self.unsent(&reply.objs);
            reply = self
                .conn
                .error("the reply is larger than the frames of a plugin pipe may be");
            if self.too_much(&reply.data, &[]) {
                reply.data = Payload::default();
            }
        }
        Frame::Reply(Reply {
            id,
            status: reply.status.0,
            refs: reply.objs,
            data: reply.data,
        })
    }

    // ---- The pollers.

    pub(super) fn spawn_pollers(
        self: &Arc<Self>,
        threads: &mut Vec<JoinHandle<()>>,
    ) -> io::Result<()> {
        for _ in 0..POLLERS {
            let shared = self.clone();
            threads.push(spawn("poll", move || shared.poll_all())?);
        }
        Ok(())
    }

    fn begin(self: &Arc<Self>, id: u64, future: ServedFuture) {
        let waker = Waker::from(Arc::new(Again {
            shared: self.clone(),
            id,
        }));
        let mut state = self.lock();
        let task = Task {
            work: Some(Work { future, waker }),
            cancels: Vec::new(),
            dropped: false,
            wanted: false,
        };
        // Ids are not used twice, so this replaces nothing.
        state.tasks.insert(id, task);
        self.want(&mut state, id);
    }

    /// Has a task run once more. A poller that has it sees to that itself.
    pub(super) fn want(&self, state: &mut State, id: u64) {
        if let Some(task) = state.tasks.get_mut(&id)
            && !std::mem::replace(&mut task.wanted, true)
            && task.work.is_some()
        {
            state.runnable.push_back(id);
            self.to_run.notify_one();
        }
    }

    fn poll_all(&self) {
        while let Some((id, mut work, cancels, dropped)) = self.next_task() {
            let reply = if dropped {
                RawReply::status(Status::GONE)
            } else {
                for why in cancels {
                    work.future.cancel(&why);
                }
                match work.future.poll(&work.waker) {
                    Poll::Ready(reply) => reply,
                    Poll::Pending => {
                        let mut state = self.lock();
                        if let Some(task) = state.tasks.get_mut(&id) {
                            task.work = Some(work);
                            if std::mem::take(&mut task.wanted) {
                                self.want(&mut state, id);
                            }
                        }
                        continue;
                    }
                }
            };
            // The op has stopped before anyone hears that it did.
            drop(work);
            let reply = self.reply(id, reply);
            let mut state = self.lock();
            state.tasks.remove(&id);
            let left = state.push(reply);
            drop(state);
            drop(left);
            self.to_write.notify_one();
        }
    }

    /// `None` once there will be no more.
    fn next_task(&self) -> Option<(u64, Work, Vec<Vec<u8>>, bool)> {
        let mut state = self.lock();
        loop {
            while let Some(id) = state.runnable.pop_front() {
                if let Some(task) = state.tasks.get_mut(&id)
                    && let Some(work) = task.work.take()
                {
                    task.wanted = false;
                    return Some((id, work, std::mem::take(&mut task.cancels), task.dropped));
                }
            }
            // The end made every idle task runnable, and whoever still has one
            // comes back here with it.
            if state.ended.is_some() {
                return None;
            }
            state = self
                .to_run
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// The ids of what one side asks are 1, 2, 3 and so on.
fn next(last_id: &mut u64, id: u64) -> Result<(), String> {
    *last_id += 1;
    match id == *last_id {
        true => Ok(()),
        false => Err(format!("the id {id} came where {last_id} was next")),
    }
}

/// The waker of a task.
struct Again {
    shared: Arc<Shared>,
    id: u64,
}

impl Wake for Again {
    fn wake(self: Arc<Self>) {
        self.shared.want(&mut self.shared.lock(), self.id);
    }
}
