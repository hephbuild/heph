//! A guest: a plugin that heph reaches over the connection of its host. It has a session and an
//! agreement of its own there.
//!
//! A link knows one object 0 for each side, and those are the roots of heph and of the host. So each
//! side of a guest's session holds the other side's root as a counted reference. heph holds it in the
//! [`Open`], the plugin in the root that [`accept_guest`](super::accept_guest) made. The lines have a
//! weak reference. Once the session is over, a handle can no longer reach the root, like the root of
//! a link.
//!
//! An object of the guest gets the line of the message that it came in. For the two roots that is the
//! line of the host, so they are taken as bare references. For all other objects it is the guest's
//! own line.

use super::{Line, Open, Remote};
use crate::link::{self, ConnectError, Payload, PortFns};
use std::sync::{Arc, Weak};

/// What a session goes over, as heph holds it. Dropping it ends the session.
#[derive(Debug)]
pub enum Connection {
    Link(link::Connection),
    Guest {
        /// This field stays before `host`, so that it is dropped first. The drop of `host` can close
        /// the link that `root` uses.
        root: Arc<link::Remote>,
        host: Arc<Open>,
    },
}

impl Connection {
    pub(super) fn root(&self, line: &Line) -> Remote {
        line.root(match self {
            Self::Link(connection) => connection.peer(),
            Self::Guest { root, .. } => root.peer(),
        })
    }

    /// The other side's root, for the lines of the session. `None` where the root of the link is the
    /// right one.
    pub(super) fn guest(&self) -> Option<Weak<link::Remote>> {
        match self {
            Self::Link(_) => None,
            Self::Guest { root, .. } => Some(Arc::downgrade(root)),
        }
    }

    pub(super) fn functions(&self) -> PortFns {
        match self {
            Self::Link(connection) => connection.functions(),
            Self::Guest { root, .. } => root.functions(),
        }
    }
}

/// What answered heph's hello.
#[derive(Debug)]
pub struct Connected {
    pub connection: Connection,
    /// The plugin's hello.
    pub hello: Payload,
}

impl Connected {
    /// A guest that `host` has opened. `root` is as it came in the reply. The host's connection stays
    /// open for as long as the guest exists.
    pub fn guest(root: Remote, host: Arc<Open>, hello: Vec<u8>) -> anyhow::Result<Self> {
        let root = Arc::new(root.into_link()?);
        Ok(Self {
            connection: Connection::Guest { root, host },
            hello: hello.into(),
        })
    }
}

/// Why nothing answered heph's hello, or why the answer was a refusal.
#[derive(Debug)]
pub enum OpenError {
    Link(ConnectError),
    /// `host` did not open its guest. The error is the host's own.
    Host {
        host: String,
        error: anyhow::Error,
    },
}

impl From<ConnectError> for OpenError {
    fn from(error: ConnectError) -> Self {
        Self::Link(error)
    }
}

impl From<link::Connected> for Connected {
    fn from(connected: link::Connected) -> Self {
        let link::Connected { connection, hello } = connected;
        Self {
            connection: Connection::Link(connection),
            hello,
        }
    }
}
