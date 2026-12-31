//! `endpoints = {name: heph.core.endpoint(protocol, port, program = ?)}`: what
//! a target serves for a client to connect to (a debugger), each with an
//! opaque protocol label and a default port.
//!
//! Nothing here reaches a hash: it is [`TargetMeta`](crate::TargetMeta). The
//! client may choose the port a run binds, and that port is runtime-only.

use hmodel::endpoint::EndpointName;
use hmodel::htaddr::Addr;
use std::num::NonZeroU16;
use std::sync::Arc;

/// The most endpoints one target may declare.
pub const MAX_ENDPOINTS: usize = 8;

/// The longest endpoint protocol label: `[a-z0-9-]{1,32}`.
pub const MAX_PROTOCOL_LEN: usize = 32;

/// Whether `protocol` is a well-formed label: `[a-z0-9-]{1,32}`. heph never
/// interprets the label.
pub fn is_protocol(protocol: &str) -> bool {
    !protocol.is_empty()
        && protocol.len() <= MAX_PROTOCOL_LEN
        && protocol
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// One endpoint as declared, before any check: the value of an `endpoints`
/// entry, with its name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct EndpointDecl {
    pub name: String,
    pub protocol: String,
    /// Wide enough to carry a declared `0`, negative or over-range port to
    /// the check that refuses it.
    pub port: i64,
    /// A target address, absolute: the dep whose single output is the
    /// program a client debugs.
    pub program: Option<String>,
}

impl EndpointDecl {
    pub fn new(name: impl Into<String>, protocol: impl Into<String>, port: i64) -> Self {
        Self {
            name: name.into(),
            protocol: protocol.into(),
            port,
            program: None,
        }
    }

    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = Some(program.into());
        self
    }
}

/// A checked endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct EndpointSpec {
    pub name: EndpointName,
    /// heph never interprets it: the client maps it to an attach
    /// configuration.
    pub protocol: Arc<str>,
    /// The port a run binds when the client names none.
    pub port: NonZeroU16,
    /// The dep whose single output is the program. The engine checks that it
    /// is a dep with a single output.
    pub program: Option<Addr>,
}

impl EndpointSpec {
    pub fn new(name: EndpointName, protocol: impl Into<Arc<str>>, port: NonZeroU16) -> Self {
        Self {
            name,
            protocol: protocol.into(),
            port,
            program: None,
        }
    }

    /// The declaration [`EndpointSpec`] checks back into.
    pub fn to_decl(&self) -> EndpointDecl {
        EndpointDecl {
            name: self.name.as_str().to_owned(),
            protocol: self.protocol.to_string(),
            port: i64::from(self.port.get()),
            program: self.program.as_ref().map(Addr::format),
        }
    }
}
