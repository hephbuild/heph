//! Sending an op, and its reply.

use super::cancel::Reason;
use super::{Bytes, Line, Refs, Session};
use crate::link::{self, Failure, Message, guarded};
use crate::op::{self, Buffer, Op, Reply, ReplyIn, Request, RequestOut, Terms, caught};
use crate::positions::Refs as _;
use anyhow::{Context, bail, ensure};
use std::cell::RefCell;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Poll, ready};

/// An object of the other side. A generated `Handle` has a method for each of its ops. Dropping it
/// ends the reference.
#[derive(Debug)]
pub struct Remote {
    pub(super) to: To,
    pub(super) line: Line,
}

#[derive(Debug)]
pub(super) enum To {
    /// The root object of the session, which this handle does not hold. For the session of a guest it
    /// is the root that the line knows ([`Line::guests_root`]), and not the root of the link.
    Root(link::Peer),
    Object(link::Remote),
}

impl Remote {
    pub(super) fn root(peer: link::Peer, line: Line) -> Self {
        let to = To::Root(peer);
        Self { to, line }
    }

    pub(super) fn object(remote: link::Remote, line: Line) -> Self {
        let to = To::Object(remote);
        Self { to, line }
    }

    /// The bare reference, without a line. It is for a relay, whose two sides have an agreement of
    /// their own. Fails for the root of a connection.
    pub fn into_link(self) -> anyhow::Result<link::Remote> {
        match self.to {
            To::Object(remote) => Ok(remote),
            To::Root(_) => bail!("the root object of a connection is no reference"),
        }
    }

    /// Writes a request and hands it to `send`. Fails if the line is not open. The first argument of
    /// `send` is the id to send the request under.
    fn send<O: Op<Session>, R>(
        &self,
        request: RequestOut<'_, O, Session>,
        send: impl FnOnce(u32, &[u8], Refs) -> R,
    ) -> anyhow::Result<R> {
        self.line.check_sends::<O>()?;
        self.write::<O, R>(request, send)
    }

    /// Starts `create`, which opens the line.
    pub(super) fn first<O: Op<Session>>(
        &self,
        request: RequestOut<'_, O, Session>,
    ) -> anyhow::Result<link::ReplyFuture> {
        self.write::<O, _>(request, |op, data, refs| self.start_raw(op, data, refs))
    }

    fn start_raw(&self, op: u32, data: &[u8], refs: Refs) -> link::ReplyFuture {
        match &self.to {
            To::Root(peer) => match self.line.guests_root() {
                None => peer.start(op, data, refs.into_entries()),
                Some(Some(root)) => root.start(op, data, refs.into_entries()),
                Some(None) => link::ReplyFuture::failed(Failure::Gone),
            },
            To::Object(remote) => remote.start(op, data, refs.into_entries()),
        }
    }

    fn write<O: Op<Session>, R>(
        &self,
        request: RequestOut<'_, O, Session>,
        send: impl FnOnce(u32, &[u8], Refs) -> R,
    ) -> anyhow::Result<R> {
        let mut buffer = Lent::new();
        let terms = self.line.sending();
        let to = &mut buffer.0;
        let written = caught(|| <O::Request as Request<Session>>::write(request, terms, to));
        let counted = written.and_then(|(data, refs)| {
            self.line.check_count(refs.len())?;
            Ok((data, refs))
        });
        let (data, refs) = counted.with_context(|| format!("sending {}", O::NAME))?;
        Ok(send(self.line.id_of::<O>(), data, refs))
    }
}

/// The buffer of this thread. It is taken out while it is in use, because the code that serves the op
/// may send ops itself.
struct Lent(Buffer);

/// How much of its buffer a thread keeps between two requests. A longer request is rare, and the
/// memory above this size is freed.
const KEPT_BYTES: usize = 256 << 10;

thread_local! {
    static BUFFER: RefCell<Buffer> = RefCell::default();
}

impl Lent {
    fn new() -> Self {
        // A thread that is ending may have dropped its buffer already.
        Self(BUFFER.try_with(RefCell::take).unwrap_or_default())
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        let mut buffer = std::mem::take(&mut self.0);
        buffer.trim(KEPT_BYTES);
        let _gone = BUFFER.try_with(|kept| kept.replace(buffer));
    }
}

pub(super) fn receive<O: Op<Session>>(
    answer: Result<Message, Failure>,
    line: &Line,
) -> anyhow::Result<ReplyIn<O, Session>> {
    let terms = line.receiving();
    let Message { data, refs } = match answer {
        Ok(message) => message,
        // This gets no context: the other side wrote the text, which already says what was done.
        Err(Failure::Error(message)) => {
            let read = || (line.0.whole.schema.read_error)(&message.data, &terms.features);
            return Err(guarded(read).unwrap_or_else(|panic| {
                anyhow::Error::msg(panic).context(format!("the error of {}", O::NAME))
            }));
        }
        Err(failure) => {
            return Err(anyhow::Error::new(failure).context(format!("calling {}", O::NAME)));
        }
    };
    let read = |data: Bytes, refs: Refs| {
        line.check_count(refs.len())?;
        let reply = <O::Reply as Reply<Session>>::read(data, refs, terms)?;
        <O::Reply as Reply<Session>>::check(&reply, terms)?;
        anyhow::Ok(reply)
    };
    let refs = Refs::arrived(refs, line);
    let reply = caught(|| read(data, refs));
    #[cfg(feature = "test-support")]
    if reply.is_ok() {
        super::watch::cross(O::ID);
    }
    reply.with_context(|| format!("the reply of {}", O::NAME))
}

impl op::Remote<Session> for Remote {
    type Pending<O: Op<Session>> = Pending<O>;

    fn terms(&self) -> &Terms {
        self.line.sending()
    }

    fn call<O: Op<Session>>(
        &self,
        request: RequestOut<'_, O, Session>,
    ) -> anyhow::Result<ReplyIn<O, Session>> {
        let answer = self.send::<O, _>(request, |op, data, refs| match &self.to {
            To::Root(peer) => match self.line.guests_root() {
                None => peer.call(op, data, refs.into_entries()),
                Some(Some(root)) => root.call(op, data, refs.into_entries()),
                Some(None) => Err(Failure::Gone),
            },
            To::Object(remote) => remote.call(op, data, refs.into_entries()),
        })?;
        receive::<O>(answer, &self.line)
    }

    fn start<O: Op<Session>>(&self, request: RequestOut<'_, O, Session>) -> Pending<O> {
        let started = self.send::<O, _>(request, |op, data, refs| self.start_raw(op, data, refs));
        Pending {
            started: started.map_err(Some),
            line: self.line.clone(),
            of: PhantomData,
        }
    }

    fn notify<O: Op<Session>>(&self, request: RequestOut<'_, O, Session>) -> anyhow::Result<()> {
        let sent = self.send::<O, _>(request, |op, data, refs| {
            ensure!(refs.is_empty(), "a one-way op has no references");
            match &self.to {
                To::Root(peer) => match self.line.guests_root() {
                    None => peer.notify(op, data),
                    Some(Some(root)) => root.notify(op, data),
                    // After the end of the guest the op is lost without an error, as over a link.
                    Some(None) => {}
                },
                To::Object(remote) => remote.notify(op, data),
            }
            Ok(())
        });
        let sent = sent.and_then(|sent| sent);
        if sent.is_err() {
            self.line.count_unsent();
        }
        #[cfg(feature = "test-support")]
        if sent.is_ok() {
            super::watch::cross(O::ID);
        }
        sent
    }
}

/// The reply of a started op. Dropping it abandons the op.
#[must_use = "dropping it abandons the op"]
pub struct Pending<O> {
    /// For an op that could not be sent, this holds the error until the first poll returns it.
    started: Result<link::ReplyFuture, Option<anyhow::Error>>,
    line: Line,
    of: PhantomData<fn() -> O>,
}

impl<O> Pending<O> {
    /// Asks the op to stop. Poll it at once, without waiting for a wake, and keep polling it. It
    /// answers when it has stopped, with an error or with the result that it had by then. It may be
    /// cancelled again, and the newest reason counts. After its answer this does nothing.
    pub fn cancel(&mut self, reason: Reason) {
        if let Ok(started) = &mut self.started {
            started.cancel(&(self.line.0.whole.schema.write_stop)(reason));
        }
    }
}

impl<O: Op<Session>> Future for Pending<O> {
    type Output = anyhow::Result<ReplyIn<O, Session>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let answer = match &mut self.started {
            Ok(future) => ready!(Pin::new(future).poll(cx)),
            Err(error) => {
                let error = error.take().context("it was polled after its answer");
                return Poll::Ready(Err(error.unwrap_or_else(|told| told)));
            }
        };
        Poll::Ready(receive::<O>(answer, &self.line))
    }
}

impl<O: Op<Session>> std::fmt::Debug for Pending<O> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pending({})", O::NAME)
    }
}
