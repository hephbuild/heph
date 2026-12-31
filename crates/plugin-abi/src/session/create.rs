//! `create`, the first op of a connection: each side tells what it agreed on.
//!
//! Field 1 of the request and of the reply is the digest of the agreement. It is read from the bytes,
//! before anything else of the message. Two sides that agreed on different things may not even read
//! the message in the same way. A side that finds another digest than its own shuts for good.
//!
//! | | at first | then | once the digests match |
//! |---|---|---|---|
//! | heph | nothing | serves, from before it sends `create` | also sends, after the caller's check |
//! | plugin | nothing but `create` | | serves and sends, before the request is decoded |

use super::call::receive;
use super::connect::Handshake;
use super::serve::{called, started};
use super::{Answer, Arrived, Connection, Line, Remote, Session};
use crate::agree;
use crate::link::{self, Object, Outcome, Request, Start, Started};
use crate::op::{Op, ReplyIn, RequestOut};
use anyhow::{anyhow, bail, ensure};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

const NEW: u8 = 0;
const SERVES: u8 = 1;
const SENDS: u8 = 2;
const OPEN: u8 = SERVES | SENDS;
/// `create` failed. A side never leaves this state.
const SHUT: u8 = 4;
/// heph has ended the plugin. A side never leaves this state either. Only the session of a guest gets
/// here, because any other session ends with its link.
const ENDED: u8 = 8;

/// The state of one side of a connection. Every op loads it once.
pub(super) struct State(AtomicU8);

impl State {
    pub(super) const fn new() -> Self {
        Self(AtomicU8::new(NEW))
    }

    /// The state of a line that had no handshake.
    pub(super) const fn open() -> Self {
        Self(AtomicU8::new(OPEN))
    }

    #[inline]
    pub(super) fn check_serves(&self) -> anyhow::Result<()> {
        self.check(SERVES)
    }

    #[inline]
    pub(super) fn check_sends(&self) -> anyhow::Result<()> {
        self.check(SENDS)
    }

    /// A thread that sees the bit also sees everything that was done before the bit was set.
    #[inline]
    fn check(&self, bit: u8) -> anyhow::Result<()> {
        match self.0.load(Ordering::Acquire) {
            state if state & bit != 0 => Ok(()),
            SHUT => bail!(NEVER_OPENED),
            ENDED => bail!(HAS_ENDED),
            _ => bail!("the connection is not open yet"),
        }
    }

    /// The only function that changes the state, so that nothing opens again what was shut.
    fn turn(&self, from: u8, to: u8) -> anyhow::Result<()> {
        let turned = (self.0).compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire);
        match turned {
            Ok(_) => Ok(()),
            Err(SHUT) => Err(anyhow!(NEVER_OPENED)),
            Err(ENDED) => Err(anyhow!(HAS_ENDED)),
            Err(_) => Err(anyhow!("this connection was created before")),
        }
    }
}

const NEVER_OPENED: &str = "the connection is shut: `create` failed";
pub(super) const HAS_ENDED: &str = "the connection is shut: heph has ended this plugin";

impl Line {
    fn state(&self) -> &State {
        &self.0.whole.state
    }

    /// The digest of the agreement, for field 1 of the reply to `create`. Zeros for a line that had
    /// no handshake.
    pub fn agreed(&self) -> [u8; 16] {
        self.0.whole.agreed
    }

    /// Whether this message has the same digest.
    fn agrees(&self, message: &[u8]) -> bool {
        agree::agreed(message) == Some(&self.0.whole.agreed[..])
    }
}

/// An open connection, as heph holds it. Dropping it closes the connection. A guest uses the
/// connection of its host, so dropping the `Open` of a guest ends only the guest.
#[derive(Debug)]
pub struct Open {
    connection: Connection,
    line: Line,
    agreement: agree::Connection,
}

impl Drop for Open {
    /// Shuts heph's side before the guest's root is dropped. Without this, a host that kept heph's
    /// root for the guest could go on calling it, because the link stays open.
    fn drop(&mut self) {
        if matches!(self.connection, Connection::Guest { .. }) {
            // This cannot fail: an `Open` exists only while the state is `OPEN`.
            let _ended = self.line.state().turn(OPEN, ENDED);
        }
    }
}

impl Open {
    /// The plugin's root object.
    pub fn root(&self) -> Remote {
        self.connection.root(&self.line)
    }

    /// The line that the ops of this connection follow.
    pub fn line(&self) -> &Line {
        &self.line
    }

    /// What heph uses of the plugin, and why not the rest.
    pub fn agreement(&self) -> &agree::Connection {
        &self.agreement
    }
}

/// Its drop shuts heph's side, unless that side is open by then. So every failure of `create` shuts
/// it.
struct Opening(Line);

impl Drop for Opening {
    fn drop(&mut self) {
        // This fails only if the side is open, or was shut already.
        let _open = self.0.state().turn(SERVES, SHUT);
    }
}

impl Handshake {
    /// Sends `create`, and opens the connection if the plugin agreed on the same.
    ///
    /// `request` gets the digest, for field 1. `check` checks the rest of the reply, and refuses a
    /// plugin with a wrong component. It cannot call any component yet. Every failure closes the
    /// connection, and so does dropping the future.
    ///
    /// The plugin may use heph's root object as soon as `create` is on its way.
    pub async fn create<'r, O: Op<Session>, T>(
        self,
        request: impl FnOnce([u8; 16]) -> RequestOut<'r, O, Session>,
        check: impl FnOnce(ReplyIn<O, Session>) -> anyhow::Result<T>,
    ) -> anyhow::Result<(Open, T)> {
        let Self {
            id,
            connection,
            line,
            agreement,
        } = self;
        let schema = line.0.whole.schema;
        let is_create = line.id_of::<O>() == schema.create;
        ensure!(is_create, "`{}` is not `create`", O::NAME);
        line.state().turn(NEW, SERVES)?;
        // This is dropped before the connection, so that no op is served while the connection closes.
        let opening = Opening(line.clone());
        let root = connection.root(&line);
        let created = root.first::<O>(request(line.agreed()));
        let answer = created?.await;
        if let Ok(message) = &answer
            && !line.agrees(&message.data)
        {
            drop(opening);
            return Err(id
                .broken("it and this heph agreed on different things")
                .into());
        }
        let checked = check(receive::<O>(answer, &line)?)?;
        line.state().turn(SERVES, OPEN)?;
        drop(opening);
        let open = Open {
            connection,
            line,
            agreement,
        };
        Ok((open, checked))
    }
}

/// The plugin's root object, which opens the plugin's side.
pub(super) struct Root<Route> {
    pub(super) line: Line,
    pub(super) route: Route,
    /// For a guest, heph's root for it. Its reference ends when heph ends this object.
    pub(super) _heph: Option<Arc<link::Remote>>,
}

impl<Route> Root<Route> {
    fn open(&self, request: &[u8]) -> anyhow::Result<()> {
        let agrees = self.line.agrees(request);
        // The state changes in one step. So a second `create` is always refused as a second one,
        // whatever is in it, and does not change the state, even if both arrive at once.
        let to = if agrees { OPEN } else { SHUT };
        self.line.state().turn(NEW, to)?;
        ensure!(
            agrees,
            "this heph is broken: it and the plugin agreed on different things"
        );
        Ok(())
    }
}

impl<Route: Fn(Arrived<'_>) -> Answer + Send + Sync + 'static> Object for Root<Route> {
    fn call(&self, op: u32, request: Request<'_>, peer: link::Peer) -> Outcome {
        called(&self.line, &self.route, op, request, peer)
    }

    fn start(self: Arc<Self>, op: u32, request: Request<'_>, cx: &Start) -> Started {
        if op == self.line.0.whole.schema.create
            && let Err(error) = self.open(request.data)
        {
            return self.line.refusal(&error).into();
        }
        started(&self.line, &self.route, op, request, cx)
    }
}
