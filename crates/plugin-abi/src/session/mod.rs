//! Typed ops over a [`link`]: what the generated code sends and serves through.
//!
//! The generated handles and `route` functions are written against [`op::Remote`] and
//! [`op::Arrived`]. This module implements both over a connection, once for every schema: what a
//! schema brings is its [`Schema`].
//!
//! | Generated code or its user wants | Here |
//! |---|---|
//! | to open a connection | [`connect`] and [`Handshake::create`], in heph; [`accept`], in a plugin |
//! | to call an object of the other side | a [`Remote`], from [`Refs::take`] or [`Cx::peer`] |
//! | to let the other side call one of its own | [`Line::serve`], and [`Refs::push`] |
//! | to serve a component of a plugin | [`Line::serve_component`], in the plugin |
//! | to call one, with the abilities that it has | [`Remote::component`], in heph |
//! | to give an object back | [`Refs::give_back`] |
//! | to answer with borrowed data | `Encoded::of(view, cx.terms())` |
//! | to send a failure, and to tell which one came | [`error`] |
//! | to stop an op, and to learn that one has to stop | [`Pending::cancel`], [`Cx::cancelled`] |
//!
//! # References
//!
//! Whoever holds a [`Refs`], a [`Remote`] or an [`Own`] owns the references in it, and its drop ends
//! them. Every step takes them by value, so whatever fails ends every one of them, once.

mod call;
pub mod cancel;
mod component;
mod connect;
mod create;
pub mod error;
mod guest;
mod refs;
mod serve;
#[cfg(feature = "test-support")]
pub mod watch;

pub use crate::link::Payload as Bytes;
pub use call::{Pending, Remote};
pub use connect::{Handshake, NotConnected, Protocol};
pub use connect::{accept, accept_guest, connect, encode_error, refuse};
pub use create::Open;
pub use guest::{Connected, Connection, OpenError};
pub use refs::{Own, Refs};
pub use serve::{Answer, Arrived, Cx, Starts};

use crate::agree::Crosses;
use crate::feature::{Feature, Features, Side};
use crate::op::{self, Terms};
use crate::{limits, link};
use anyhow::{Context as _, ensure};
use cancel::Reason;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

/// The types in which this session holds what crosses.
#[derive(Debug)]
pub enum Session {}

impl op::Session for Session {
    type Bytes = Bytes;
    type Refs = Refs;
}

type WriteError = fn(&anyhow::Error, &Features) -> Vec<u8>;

/// What a session has to know of the messages that it carries.
#[derive(Debug)]
pub struct Schema {
    /// Every feature, by its index. Generated.
    pub features: &'static [&'static Feature],
    /// The id of the op `create`, which opens a connection. No op of heph's has the same.
    pub create: u32,
    /// Whether a port with these functions has the one that the feature needs. Most need none.
    pub carries: fn(&Feature, link::PortFns) -> bool,
    /// Whether a `link` feature works between two sides that share this much. Only those are asked
    /// about, and one that does not cross is never used: see [`Over`](crate::agree::Over).
    pub crosses: Crosses,
    /// Writes the protocol's `Error`, as a plugin fails. It cannot fail: what it cannot say it leaves
    /// out.
    pub write_error: WriteError,
    /// The same as heph fails, whose errors may say less.
    pub write_heph_error: WriteError,
    /// Reads one. Bytes that are no `Error` become an error that says so.
    pub read_error: fn(&[u8], &Features) -> anyhow::Error,
    /// Writes the protocol's cancel message: [`cancel::write`].
    pub write_stop: fn(Reason) -> Vec<u8>,
    /// Reads one, and nothing in it is an error: [`cancel::read`].
    pub read_stop: fn(&[u8]) -> Reason,
}

/// How much a side sends and takes. A side may be stricter than the protocol, not laxer.
#[derive(Debug, Clone)]
pub struct Limits {
    /// How deep a message is that is taken. How long it is says `message`, for both ways.
    pub decode: buffa::DecodeOptions,
    /// Bytes of a message.
    pub message: usize,
    /// Bytes of a payload that is no message.
    pub raw: usize,
    /// References of one message.
    pub references: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            decode: limits::decode_options(),
            message: limits::MESSAGE_MAX_BYTES,
            raw: limits::RAW_MAX_BYTES,
            references: limits::MESSAGE_REFERENCES_MAX,
        }
    }
}

impl Limits {
    fn terms(&self, number: u32, features: Features) -> Terms {
        Terms {
            number,
            features,
            decode: self.decode.clone().with_max_message_size(self.message),
            longest: u32::try_from(self.message).unwrap_or(u32::MAX),
            longest_raw: self.raw,
        }
    }
}

/// What the ops of a connection, or of one component of it, hold to. A clone is the same one.
#[derive(Clone)]
pub struct Line(Arc<Shared>);

struct Shared {
    whole: Arc<Whole>,
    /// Of what this side sends.
    sending: Terms,
    /// Of what it gets. The other side may send what this one must not, over a link that lacks it.
    receiving: Terms,
    /// Of a guest's object, on heph's side: the guest's root ([`Line::holding_root`]).
    root: Option<Arc<link::Remote>>,
}

/// What all lines of one connection share.
struct Whole {
    schema: &'static Schema,
    side: Side,
    /// The schema's, for this side.
    write_error: WriteError,
    references: usize,
    unsent: AtomicU64,
    unserved: AtomicU64,
    state: create::State,
    /// The digest of what this side agreed on.
    agreed: [u8; 16],
    /// Of a guest's session: the other side's root, which is not the link's.
    guest: Option<Weak<link::Remote>>,
}

impl Whole {
    fn new(
        schema: &'static Schema,
        side: Side,
        limits: &Limits,
        state: create::State,
        agreed: [u8; 16],
        guest: Option<Weak<link::Remote>>,
    ) -> Self {
        Self {
            schema,
            side,
            write_error: match side {
                Side::Heph => schema.write_heph_error,
                Side::Plugin => schema.write_error,
            },
            references: limits.references,
            unsent: AtomicU64::new(0),
            unserved: AtomicU64::new(0),
            state,
            agreed,
            guest,
        }
    }
}

impl Line {
    /// One that is open from the start, with no handshake behind it: for a link that a test opened
    /// itself. A connection's comes from [`connect`] or [`accept`].
    ///
    /// `number` is the protocol number that both sides agreed on. Errors go out as a plugin's do.
    pub fn new(
        schema: &'static Schema,
        number: u32,
        sending: Features,
        receiving: Features,
        limits: &Limits,
    ) -> Self {
        let state = create::State::open();
        let whole = Whole::new(schema, Side::Plugin, limits, state, [0; 16], None);
        Self::of(whole, number, (sending, receiving), limits)
    }

    fn of(
        whole: Whole,
        number: u32,
        (sending, receiving): (Features, Features),
        limits: &Limits,
    ) -> Self {
        Self(Arc::new(Shared {
            whole: Arc::new(whole),
            sending: limits.terms(number, sending),
            receiving: limits.terms(number, receiving),
            root: None,
        }))
    }

    /// The id that the agreed number has for an op. Never `O::ID`, which is only the newest number's:
    /// an older peer knows the op that stood in its place.
    fn id_of<O: op::Op<Session>>(&self) -> u32 {
        O::id(self.sending().number)
    }

    /// Before an op of this side is written.
    fn check_sends<O: op::Op<Session>>(&self) -> anyhow::Result<()> {
        let Whole { schema, state, .. } = &*self.0.whole;
        // Its reply holds what has to be compared, which only `Handshake::create` does.
        ensure!(
            self.id_of::<O>() != schema.create,
            "`{}` is only sent to open a connection",
            O::NAME
        );
        state.check_sends()
    }

    /// The other side's root object. `peer` is the link's, which for a guest's session is another's.
    pub fn root(&self, peer: link::Peer) -> Remote {
        Remote::root(peer, self.clone())
    }

    /// Of a guest's session: the other side's root, unless it has ended. The outer `None` is for any
    /// other session, whose root is the link's.
    fn guests_root(&self) -> Option<Option<Arc<link::Remote>>> {
        self.0.whole.guest.as_ref().map(Weak::upgrade)
    }

    /// The line for an object of the other side. On heph's side one of a guest's holds the guest's root,
    /// so that heph ends the root after every other object of the guest: a [`Remote`] drops its line
    /// last. What comes in over such a line gets the same one.
    ///
    /// Nothing is served with it: the guest would hold its own root by an object of heph's. A plugin's
    /// line holds nothing, since a task of its own that kept an object would keep heph's root.
    ///
    /// It is no field of `Remote`, which every call of every plugin would pay for.
    fn holding_root(self) -> anyhow::Result<Self> {
        let Shared {
            whole,
            sending,
            receiving,
            root,
        } = &*self.0;
        if whole.side == Side::Plugin || whole.guest.is_none() || root.is_some() {
            return Ok(self);
        }
        let root = self.guests_root().flatten();
        Ok(Self(Arc::new(Shared {
            whole: whole.clone(),
            sending: sending.clone(),
            receiving: receiving.clone(),
            root: Some(root.context(create::HAS_ENDED)?),
        })))
    }

    /// An object of this side. `route` is the generated function, with the object it serves.
    pub fn serve(&self, route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static) -> Own {
        serve::own(self.clone(), route)
    }

    /// How many one-way ops could not be sent. Their senders were told, and mostly do not look. One
    /// that is sent after the close is not counted: like one that is on its way then, it is lost
    /// without a word.
    pub fn unsent(&self) -> u64 {
        self.0.whole.unsent.load(Ordering::Relaxed)
    }

    fn count_unsent(&self) {
        self.0.whole.unsent.fetch_add(1, Ordering::Relaxed);
    }

    /// How many one-way ops came in and were not served, because they could not be read or their
    /// handler panicked. Their sender does not learn of it.
    pub fn unserved(&self) -> u64 {
        self.0.whole.unserved.load(Ordering::Relaxed)
    }

    fn count_unserved(&self) {
        self.0.whole.unserved.fetch_add(1, Ordering::Relaxed);
    }

    /// What may be in a message that arrives, for one whose converter asks.
    pub fn features(&self) -> &Features {
        &self.receiving().features
    }

    fn sending(&self) -> &Terms {
        &self.0.sending
    }

    /// What the other side's messages are held to: to read one with that came inside of a reply.
    pub fn receiving(&self) -> &Terms {
        &self.0.receiving
    }

    fn check_count(&self, refs: usize) -> anyhow::Result<()> {
        let most = self.0.whole.references;
        ensure!(
            refs <= most,
            "{refs} references are too many for one message, which takes {most}"
        );
        Ok(())
    }

    fn refusal(&self, error: &anyhow::Error) -> link::Refusal {
        let error = (self.0.whole.write_error)(error, &self.sending().features);
        link::Refusal::Error(error.into())
    }
}

impl std::fmt::Debug for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Line")
    }
}
