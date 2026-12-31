//! Serving an op that came in.

use super::cancel::{Cancelled, Reason, Signal};
use super::{Line, Own, Refs, Remote, Session, Whole};
use crate::link::{self, Message, Outcome, Refusal, Started};
use crate::op::{self, Op, Reply, ReplyOut, Request, RequestIn, Terms};
use anyhow::Context;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll, Waker};

/// What a served method gets besides its request. A clone is about the same op.
#[derive(Debug, Clone)]
pub struct Cx {
    line: Line,
    peer: link::Peer,
    /// Only an op that came through `start` has one.
    stop: Option<Signal>,
}

impl Cx {
    /// Resolves once the caller wants the op to stop, with the reason. Then stop soon, and answer,
    /// because the caller waits for the answer. For an op that came through `call` it never resolves.
    ///
    /// It does not resolve either when the op ends or its caller drops it. The served future is
    /// dropped then, and must itself end the work that it began elsewhere.
    pub fn cancelled(&self) -> Cancelled {
        let stop = self.stop.as_ref();
        stop.map_or_else(Cancelled::never, Signal::cancelled)
    }

    /// The newest reason for which the caller wants the op to stop, if it does.
    pub fn cancel_reason(&self) -> Option<Reason> {
        self.stop.as_ref()?.reason()
    }

    /// The terms of what this side sends, for `Encoded::of`.
    pub fn terms(&self) -> &Terms {
        self.line.sending()
    }

    /// The other side's root object. You may keep it, and a separate task may call it at any time.
    ///
    /// Until the handler has waited for something, it may send this object only one-way ops. Up to
    /// that point the handler runs inside the other side's `call` or `start`, where no other op may be
    /// sent. This holds for the first part of an `async` handler too.
    pub fn peer(&self) -> Remote {
        self.line.root(self.peer)
    }

    /// The line that this op came in over. Use it to serve an object of this side.
    pub fn line(&self) -> &Line {
        &self.line
    }
}

/// The answer of an object to an op.
#[derive(Debug)]
pub struct Answer(Started);

impl Answer {
    fn error(line: &Line, error: &anyhow::Error) -> Self {
        Self(line.refusal(error).into())
    }

    fn no_such_op() -> Self {
        Self(Refusal::NoSuchOp.into())
    }

    /// Whether the op is over, and failed. This is also true for an op whose request does not decode,
    /// which never reaches the object.
    pub fn is_refused(&self) -> bool {
        matches!(self.0, Started::Ready(Err(_)))
    }
}

/// Which function of the link an op came through. Each op always uses the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// One-way ops come through `call`, too.
    Call,
    Start,
}

/// An op that came in.
#[derive(Debug)]
pub struct Arrived<'r> {
    op: u32,
    data: &'r [u8],
    refs: Refs,
    way: Way,
    cx: Cx,
}

/// The storage for a request that cannot borrow from the bytes that came in.
type Room<O> = <<O as Op<Session>>::Request as Request<Session>>::Room;

impl<'r> Arrived<'r> {
    fn read<'a, O: Op<Session>>(
        self,
        room: &'a mut Room<O>,
    ) -> Result<(RequestIn<'a, O, Session>, Cx), Answer>
    where
        'r: 'a,
    {
        let Self { data, refs, cx, .. } = self;
        let counted = cx.line.check_count(op_len(&refs));
        let request = counted.and_then(|()| {
            <O::Request as Request<Session>>::read(data, room, refs, cx.line.receiving())
        });
        match request {
            Ok(request) => Ok((request, cx)),
            Err(error) => {
                let error = error.context(format!("the request of {}", O::NAME));
                Err(Answer::error(&cx.line, &error))
            }
        }
    }
}

fn op_len(refs: &Refs) -> usize {
    crate::positions::Refs::len(refs)
}

fn answer<O: Op<Session>>(reply: anyhow::Result<ReplyOut<O, Session>>, line: &Line) -> Outcome {
    let write = |reply| {
        let (data, refs) = <O::Reply as Reply<Session>>::write(reply, line.sending())?;
        line.check_count(op_len(&refs))?;
        anyhow::Ok(Message::new(data, refs.into_entries()))
    };
    let written = |reply| write(reply).with_context(|| format!("the reply of {}", O::NAME));
    let written = reply.and_then(written);
    #[cfg(feature = "test-support")]
    if written.is_ok() {
        super::watch::cross(O::ID);
    }
    written.map_err(|error| line.refusal(&error))
}

/// A one-way op that came in. The drop counts the op as lost unless it was served. A panic drops this
/// too, so it also counts.
struct Lost {
    line: Line,
    served: bool,
}

impl Drop for Lost {
    fn drop(&mut self) {
        if !self.served {
            self.line.count_unserved();
        }
    }
}

/// Takes the future that serves one started op.
#[derive(Debug)]
pub struct Starts<O> {
    line: Line,
    of: PhantomData<fn() -> O>,
}

impl<O: Op<Session>> op::Starts<O, Session> for Starts<O> {
    type Answer = Answer;

    fn with<F>(self, reply: F) -> Answer
    where
        F: Future<Output = anyhow::Result<ReplyOut<O, Session>>> + Send + 'static,
    {
        let line = self.line;
        // The future is boxed before the first poll, because it may not move after that.
        let mut reply = Box::pin(async move {
            let outcome = answer::<O>(reply.await, &line);
            #[cfg(feature = "test-support")]
            super::watch::hold(O::ID).await;
            outcome
        });
        // This poll registers no real waker, and needs none: the caller polls at least once more,
        // with its own waker, before it waits.
        let first = reply
            .as_mut()
            .poll(&mut TaskContext::from_waker(Waker::noop()));
        Answer(match first {
            Poll::Ready(outcome) => Started::Ready(outcome),
            Poll::Pending => Started::Future(reply),
        })
    }
}

impl<'r> op::Arrived<'r, Session> for Arrived<'r> {
    type Cx = Cx;
    type Answer = Answer;
    type Starts<O: Op<Session>> = Starts<O>;

    fn op(&self) -> u32 {
        self.op
    }

    fn number(&self) -> u32 {
        self.cx.line.receiving().number
    }

    fn call<O: Op<Session>>(
        self,
        serve: impl for<'a> FnOnce(
            RequestIn<'a, O, Session>,
            Cx,
        ) -> anyhow::Result<ReplyOut<O, Session>>,
    ) -> Answer {
        if self.way != Way::Call {
            return Answer::no_such_op();
        }
        let line = self.cx.line.clone();
        match self.read::<O>(&mut Room::<O>::default()) {
            Ok((request, cx)) => Answer(Started::Ready(answer::<O>(serve(request, cx), &line))),
            Err(refused) => refused,
        }
    }

    fn start<O: Op<Session>>(
        self,
        serve: impl for<'a> FnOnce(RequestIn<'a, O, Session>, Cx, Starts<O>) -> Answer,
    ) -> Answer {
        if self.way != Way::Start {
            return Answer::no_such_op();
        }
        let (line, of) = (self.cx.line.clone(), PhantomData);
        match self.read::<O>(&mut Room::<O>::default()) {
            Ok((request, cx)) => serve(request, cx, Starts { line, of }),
            Err(refused) => refused,
        }
    }

    fn notify<O: Op<Session>>(
        self,
        serve: impl for<'a> FnOnce(RequestIn<'a, O, Session>, Cx),
    ) -> Answer {
        if self.way != Way::Call {
            return Answer::no_such_op();
        }
        let line = self.cx.line.clone();
        let mut lost = Lost {
            line,
            served: false,
        };
        match self.read::<O>(&mut Room::<O>::default()) {
            Ok((request, cx)) => {
                serve(request, cx);
                lost.served = true;
                #[cfg(feature = "test-support")]
                super::watch::cross(O::ID);
                Answer(Started::Ready(Ok(Message::default())))
            }
            Err(refused) => refused,
        }
    }

    fn unknown(self) -> Answer {
        Answer::no_such_op()
    }
}

/// An object of this side, as the link calls it.
struct Served<Route> {
    line: Line,
    route: Route,
}

pub(super) fn own(
    line: Line,
    route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
) -> Own {
    Own(Arc::new(Served { line, route }))
}

/// Serves an op that came in. `start` is `Some` only for an op that came through `start`.
fn arrive(
    line: &Line,
    route: &impl Fn(Arrived<'_>) -> Answer,
    op: u32,
    request: link::Request<'_>,
    peer: link::Peer,
    start: Option<&link::Start>,
) -> Started {
    let link::Request { data, refs } = request;
    let Whole { schema, state, .. } = &*line.0.whole;
    if let Err(error) = state.check_serves() {
        return line.refusal(&error).into();
    }
    let refs = Refs::arrived(refs, line);
    let way = start.map_or(Way::Call, |_| Way::Start);
    let stop = start.map(|start| Signal::new(start.cancel(), schema.read_stop));
    let line = line.clone();
    let cx = Cx { line, peer, stop };
    route(Arrived {
        op,
        data,
        refs,
        way,
        cx,
    })
    .0
}

/// [`link::Object::call`] of an object that `route` serves.
pub(super) fn called(
    line: &Line,
    route: &impl Fn(Arrived<'_>) -> Answer,
    op: u32,
    request: link::Request<'_>,
    peer: link::Peer,
) -> Outcome {
    match arrive(line, route, op, request, peer, None) {
        Started::Ready(outcome) => outcome,
        // Only an op that came through `start` gets a future.
        Started::Future(_) => Err(Refusal::NoSuchOp),
    }
}

/// [`link::Object::start`] of an object that `route` serves.
pub(super) fn started(
    line: &Line,
    route: &impl Fn(Arrived<'_>) -> Answer,
    op: u32,
    request: link::Request<'_>,
    cx: &link::Start,
) -> Started {
    arrive(line, route, op, request, cx.peer(), Some(cx))
}

impl<Route: Fn(Arrived<'_>) -> Answer + Send + Sync + 'static> link::Object for Served<Route> {
    fn call(&self, op: u32, request: link::Request<'_>, peer: link::Peer) -> Outcome {
        called(&self.line, &self.route, op, request, peer)
    }

    fn start(self: Arc<Self>, op: u32, request: link::Request<'_>, cx: &link::Start) -> Started {
        started(&self.line, &self.route, op, request, cx)
    }
}
