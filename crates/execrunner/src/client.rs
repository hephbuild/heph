//! Whether a process inside a target can reach an endpoint heph serves on this
//! host. The *client* is the heph process the user ran.
//!
//! Some credential presentations need a live connection from inside the
//! target back to heph: a metadata server on this host's loopback, or the
//! credential helper's Unix socket. Only what executes the target knows where
//! it runs, and only once it runs. A container's network is its daemon's: a
//! daemon in a VM (Docker Desktop) gives a `--network=host` container the VM's
//! loopback, not this host's. So heph asks the runner at run time
//! ([`HostRoute::route_to_client`]). The answer is never read from a def and
//! reaches no hash.
//!
//! A runner answers [`ClientRoute::Direct`] (the endpoint as it is) or
//! [`ClientRoute::Unreachable`]. No runner forwards the endpoint into its
//! environment. That would be another answer, with the address the target
//! should use there. The enum is non-exhaustive so that such an answer can be
//! added without breaking a runner.
//!
//! [`HostRoute::route_to_client`]: crate::registry::HostRoute::route_to_client

use std::net::SocketAddr;
use std::path::PathBuf;

/// An endpoint heph serves on this host for one run, which a process inside
/// the target has to reach.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClientEndpoint {
    /// A TCP listener on this host's loopback (`127.0.0.1:<port>`), e.g. a
    /// metadata server a credential is presented through.
    Loopback(SocketAddr),
    /// The credential helper's Unix socket at `path` on this host, which the
    /// target reaches by running `command` with the socket's path as an
    /// argument. `command` is heph's own binary, at its path on this host.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    HelperSocket { path: PathBuf, command: PathBuf },
}

impl ClientEndpoint {
    /// [`ClientEndpoint::HelperSocket`].
    pub fn helper_socket(path: impl Into<PathBuf>, command: impl Into<PathBuf>) -> Self {
        Self::HelperSocket {
            path: path.into(),
            command: command.into(),
        }
    }
}

impl std::fmt::Display for ClientEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Loopback(addr) => write!(f, "a listener on {addr}, on this host's loopback"),
            Self::HelperSocket { path, command } => write!(
                f,
                "the credential helper socket {}, reached by running {}",
                path.display(),
                command.display()
            ),
        }
    }
}

/// How a process inside a target reaches a [`ClientEndpoint`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClientRoute {
    /// At the endpoint as it is: the target shares this host's loopback (and,
    /// for a socket, its filesystem and binaries).
    Direct,
    /// The target cannot reach it. The engine reports `reason` in its refusal.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    Unreachable { reason: String },
}

impl ClientRoute {
    /// [`ClientRoute::Unreachable`] with `reason`.
    pub fn unreachable(reason: impl Into<String>) -> Self {
        Self::Unreachable {
            reason: reason.into(),
        }
    }
}
