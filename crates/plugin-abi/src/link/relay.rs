//! What a relay serves on one connection to pass on to another: the other side's messages, unread.
//!
//! A relay has two connections, heph's with the host and the host's with a guest. Each side's root is
//! served to the other as an object that [`pass_on`] or [`pass_on_to`] makes. References are the only
//! part of a message that changes on the way, since an id is of one connection:
//!
//! | Comes in as | Goes on as |
//! |---|---|
//! | an object of the sender's | an object of the relay's, which passes on in turn |
//! | such an object, given back | the receiver's own object |
//!
//! An answer that is no message goes on as an error: `HEPH_GONE` would say that the host is gone,
//! where only its guest is.

use super::{
    Cancel, ErrorEncoder, Failure, Message, Object, Outcome, Peer, Ref, Refs, Refusal, Remote,
    ReplyFuture, Request, Start, Started,
};
use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

/// Passes on to an object that somebody else holds too: heph's root for a guest. `error` makes the
/// protocol's `Error` of what the relay itself has to say.
pub fn pass_on(to: Arc<Remote>, error: ErrorEncoder) -> Arc<dyn Object> {
    let to = To::Shared(to);
    Arc::new(PassesOn { to, error })
}

/// Passes on to the root of another connection: a guest's. `open` is dropped with what this returns, so
/// put there what ends the guest, for example its [`Connection`](super::Connection).
pub fn pass_on_to(
    peer: Peer,
    open: impl Send + Sync + 'static,
    error: ErrorEncoder,
) -> Arc<dyn Object> {
    let to = To::Root {
        peer,
        _open: Box::new(open),
    };
    Arc::new(PassesOn { to, error })
}

struct PassesOn {
    to: To,
    error: ErrorEncoder,
}

enum To {
    Root {
        peer: Peer,
        _open: Box<dyn Any + Send + Sync>,
    },
    Shared(Arc<Remote>),
    /// It came in a message. Each reference gets a [`PassesOn`] of its own, even when two are to the same
    /// object. So that [`PassesOn`] is the only owner of the reference, and can give it back.
    Sent(Remote),
}

impl Object for PassesOn {
    /// Only the sender knows whether this is a one-way op, so only the sender's end checks what may be
    /// sent from where. The relay does not check. This thread can be inside a call of the side that the
    /// op goes on to, and from there a one-way op may be sent.
    fn call(&self, op: u32, request: Request<'_>, _: Peer) -> Outcome {
        let refs = passed(request.refs, self.error)?;
        let (conn, id) = match &self.to {
            To::Root { peer, .. } => (peer.conn, 0),
            To::Shared(remote) => (remote.conn, remote.id),
            To::Sent(remote) => (remote.conn, remote.id),
        };
        let answer = conn.call_unchecked(id, op, request.data, refs);
        answered(answer, self.error)
    }

    fn start(self: Arc<Self>, op: u32, request: Request<'_>, cx: &Start) -> Started {
        let refs = match passed(request.refs, self.error) {
            Ok(refs) => refs,
            Err(refused) => return refused.into(),
        };
        let reply = match &self.to {
            To::Root { peer, .. } => peer.start(op, request.data, refs),
            To::Shared(remote) => remote.start(op, request.data, refs),
            To::Sent(remote) => remote.start(op, request.data, refs),
        };
        // It does not keep `self`: an object may be given back while an op of it runs.
        Started::future(Passing {
            reply,
            cancel: cx.cancel(),
            told: None,
            error: self.error,
        })
    }
}

/// A started op, on its way. Its drop abandons the op on the other side.
struct Passing {
    reply: ReplyFuture,
    cancel: Cancel,
    /// The newest cancel that the other side has been told of.
    told: Option<Arc<[u8]>>,
    error: ErrorEncoder,
}

impl Future for Passing {
    type Output = Outcome;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Outcome> {
        // Whoever cancels polls next, without a wake, so nothing here waits for a cancel. Each cancel is
        // an allocation of its own, so the pointer tells two of them apart. `told` keeps the last one
        // alive, so that the next one cannot get the same address.
        if let Some(why) = self.cancel.why()
            && !(self.told.as_ref()).is_some_and(|told| Arc::ptr_eq(told, &why))
        {
            self.reply.cancel(&why);
            self.told = Some(why);
        }
        let answer = ready!(Pin::new(&mut self.reply).poll(cx));
        Poll::Ready(answered(answer, self.error))
    }
}

fn answered(answer: Result<Message, Failure>, error: ErrorEncoder) -> Outcome {
    match answer {
        Ok(Message { data, refs }) => Ok(Message::new(data, passed(refs, error)?)),
        Err(Failure::Error(Message { data, refs })) => {
            Err(Refusal::Error(Message::new(data, passed(refs, error)?)))
        }
        Err(Failure::NoSuchOp) => Err(Refusal::NoSuchOp),
        Err(failure) => Err(refuses(&failure.to_string(), error)),
    }
}

fn refuses(why: &str, error: ErrorEncoder) -> Refusal {
    let text = format!("the plugin's host cannot pass it on: {why}");
    Refusal::Error(error(&text).into())
}

/// `refs` as the other connection has them. All of them are ended if one cannot go on.
fn passed(refs: Refs, error: ErrorEncoder) -> Result<Refs, Refusal> {
    let pass = |entry| match entry? {
        Ref::Remote(remote) => {
            let to = To::Sent(remote);
            Some(Ref::Local(Arc::new(PassesOn { to, error })))
        }
        Ref::Local(object) => given_back(object).map(Ref::Remote),
    };
    let passed: Option<Refs> = refs.0.into_iter().map(pass).collect();
    passed.ok_or_else(|| {
        refuses(
            "it gives back an object that the other side never sent",
            error,
        )
    })
}

/// What `object` passes on to, to go back to where it is from. `None` if it passes on to nothing that was
/// sent, or if a call of it still runs: an object may not be given back during a call of it.
fn given_back(object: Arc<dyn Object>) -> Option<Remote> {
    let object: Arc<dyn Any + Send + Sync> = object;
    let object = object.downcast::<PassesOn>().ok()?;
    match Arc::into_inner(object)?.to {
        To::Sent(remote) => Some(remote),
        To::Root { .. } | To::Shared(_) => None,
    }
}

#[cfg(test)]
mod tests;
