//! Asking a started op to stop, with the reason.
//!
//! The caller cancels a [`Pending`](super::Pending) and keeps polling it: the op answers once it has
//! stopped, or with its result if it was done already. The handler learns of it from its
//! [`Cx`](super::Cx). Dropping a `Pending` is something else: the handler's future is dropped, too,
//! and no cancel arrives.
//!
//! Nothing answers a cancel, so there is no way to report an error in one. Bytes that cannot be read
//! as a [`Reason`] count as [`Reason::Request`].

use crate::limits::decode_options;
use crate::link;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

/// Why an op has to stop. For every reason the op must do the same: stop soon, then answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Reason {
    /// Nobody wants the result any more.
    #[default]
    Request,
    /// The op took longer than its caller allows. The caller treats that as a failure, not a cancel.
    Timeout,
    /// The caller is about to close the connection.
    Shutdown,
}

/// The cancel message of a schema.
pub trait StopMessage: buffa::Message {
    fn new(reason: Reason) -> Self;

    /// `None` if the message has no reason, or one that this side does not know.
    fn reason(&self) -> Option<Reason>;
}

pub fn write<M: StopMessage>(reason: Reason) -> Vec<u8> {
    M::new(reason).encode_to_vec()
}

pub fn read<M: StopMessage>(bytes: &[u8]) -> Reason {
    let message = decode_options().decode_from_slice::<M>(bytes);
    let reason = message.ok().and_then(|message| message.reason());
    reason.unwrap_or_default()
}

/// `Schema::read_stop`.
type ReadStop = fn(&[u8]) -> Reason;

/// The caller's wish that a served op stops. A clone is about the same op.
#[derive(Debug, Clone)]
pub(super) struct Signal {
    signal: link::Cancel,
    read: ReadStop,
}

impl Signal {
    pub(super) fn new(signal: link::Cancel, read: ReadStop) -> Self {
        Self { signal, read }
    }

    pub(super) fn reason(&self) -> Option<Reason> {
        self.signal.why().map(|why| (self.read)(&why))
    }

    pub(super) fn cancelled(&self) -> Cancelled {
        Cancelled(Some((self.signal.cancelled(), self.read)))
    }
}

/// Resolves once the caller has cancelled the op: see [`Cx::cancelled`](super::Cx::cancelled).
#[derive(Debug)]
#[must_use = "a future does nothing until it is awaited"]
pub struct Cancelled(Option<(link::Cancelled, ReadStop)>);

impl Cancelled {
    pub(super) fn never() -> Self {
        Self(None)
    }
}

impl Future for Cancelled {
    type Output = Reason;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Reason> {
        let Some((signal, read)) = &mut self.0 else {
            return Poll::Pending;
        };
        let why: Poll<Arc<[u8]>> = Pin::new(signal).poll(cx);
        why.map(|why| read(&why))
    }
}
