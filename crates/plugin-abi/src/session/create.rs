//! `create`, the first op of a connection: each side tells what it agreed on.
//!
//! Field 1 of the request and of the reply is the digest of the agreement. It is read from the bytes,
//! before anything else of the message is, since two sides that agreed on different things may not
//! even read the message alike. Whoever finds another digest than its own shuts its side for good.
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
/// `create` failed. Nothing leads out of it.
const SHUT: u8 = 4;
/// heph has ended the plugin, and nothing leads out of this either. Only a guest's session gets here:
/// any other is over with its link.
const ENDED: u8 = 8;

/// How far one side of a connection is. Every op loads it once.
pub(super) struct State(AtomicU8);

impl State {
    pub(super) const fn new() -> Self {
        Self(AtomicU8::new(NEW))
    }

    /// Of a line that never was a handshake.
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

    /// Whoever sees the bit sees all that was done before it was set.
    #[inline]
    fn check(&self, bit: u8) -> anyhow::Result<()> {
        match self.0.load(Ordering::Acquire) {
            state if state & bit != 0 => Ok(()),
            SHUT => bail!(NEVER_OPENED),
            ENDED => bail!(HAS_ENDED),
            _ => bail!("the connection is not open yet"),
        }
    }

    /// The only way on, so that nothing opens again what was shut.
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

    /// The digest of the agreement, for field 1 of the reply to `create`. Zeros for a line that
    /// never was a handshake.
    pub fn agreed(&self) -> [u8; 16] {
        self.0.whole.agreed
    }

    /// Whether this message has the same digest.
    fn agrees(&self, message: &[u8]) -> bool {
        agree::agreed(message) == Some(&self.0.whole.agreed[..])
    }
}

/// An open connection, as heph holds it. Dropping it closes the connection. That of a guest is its host's,
/// so there only the guest ends.
#[derive(Debug)]
pub struct Open {
    connection: Connection,
    line: Line,
    agreement: agree::Connection,
}

impl Drop for Open {
    /// Before the guest's root goes, and on heph's own side: a host that kept heph's root for the guest
    /// could go on calling it, since the link stays open.
    fn drop(&mut self) {
        if matches!(self.connection, Connection::Guest { .. }) {
            // It is open, or there would be no `Open`.
            let _ended = self.line.state().turn(OPEN, ENDED);
        }
    }
}

impl Open {
    /// The plugin's root object.
    pub fn root(&self) -> Remote {
        self.connection.root(&self.line)
    }

    /// What the ops of this connection hold to.
    pub fn line(&self) -> &Line {
        &self.line
    }

    /// What heph uses of the plugin, and why not the rest.
    pub fn agreement(&self) -> &agree::Connection {
        &self.agreement
    }
}

/// Shuts heph's side, unless it was opened. Whatever fails between the two passes its drop.
struct Opening(Line);

impl Drop for Opening {
    fn drop(&mut self) {
        // It is open, or was shut already.
        let _open = self.0.state().turn(SERVES, SHUT);
    }
}

impl Handshake {
    /// Sends `create`, and opens the connection if the plugin agreed on the same.
    ///
    /// `request` gets the digest, for field 1. `check` judges the rest of the reply, which is where a
    /// plugin with a wrong component is turned down; it can call none of them yet. Whatever fails
    /// closes the connection, and so does dropping the future.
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
        // Dropped before the connection is, so that nothing gets through while it closes.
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

/// The plugin's root object, which opens its side.
pub(super) struct Root<Route> {
    pub(super) line: Line,
    pub(super) route: Route,
    /// Of a guest: heph's root for it, whose reference ends as heph ends this object.
    pub(super) _heph: Option<Arc<link::Remote>>,
}

impl<Route> Root<Route> {
    fn open(&self, request: &[u8]) -> anyhow::Result<()> {
        let agrees = self.line.agrees(request);
        // One step, so that a second one is refused as such, whatever is in it, and harms nobody,
        // even if both come at once.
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
