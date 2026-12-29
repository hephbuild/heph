//! `heph_plugin_connect`, both ways.

use super::port::{self, PeerPort};
use super::raw::*;
use super::{ForeignMsg, msg};
use crate::link::wire::{Conn, End, RawReply, Status, Transport};
use crate::link::{Answer, ConnectError, Connected, ErrorEncoder, Link, Object, Plugin, guarded};
use std::sync::Arc;

/// The C layer of `heph_plugin_connect`.
const LAYER: Link = Link::C { layer: 1 };

/// The entry of a plugin, from a library or from this process.
#[derive(Clone, Copy)]
pub struct Entry(HephPluginConnect);

impl Entry {
    /// # Safety
    /// `connect` keeps the rules of `heph_plugin.h`, and stays callable until the
    /// process exits.
    pub const unsafe fn new(connect: HephPluginConnect) -> Self {
        Self(connect)
    }

    /// The entry that [`export_plugin!`](crate::export_plugin) would export, without
    /// a library around it.
    pub const fn of<P: Plugin>() -> Self {
        Self(accept::<P>)
    }

    /// What carries its connections. heph's hello depends on it.
    pub fn link(&self) -> Link {
        LAYER
    }

    /// Opens a connection. `root` is the object 0 that the plugin calls, and
    /// `error` makes the protocol's `Error` out of a text.
    pub fn connect(
        &self,
        hello: &[u8],
        root: Arc<dyn Object>,
        error: ErrorEncoder,
    ) -> Result<Connected, ConnectError> {
        let conn = Conn::open(End::Heph, root, error);
        let request = msg::lend(hello, &[]);
        let mut reply = HephMsg::EMPTY;
        let mut plugin = HephPort {
            ctx: std::ptr::null_mut(),
            vt: std::ptr::null(),
        };
        // SAFETY: the promise of `new`; `*reply` and `*plugin` are zeroed, and
        // our port lives until the process exits.
        let status = unsafe {
            (self.0)(
                &raw const request,
                port::serve(conn),
                &raw mut reply,
                &raw mut plugin,
            )
        };
        // SAFETY: the plugin fills the reply either way, and it is released once.
        let hello = unsafe { ForeignMsg::new(reply) }.into();
        if status != 0 {
            conn.close();
            return Err(ConnectError::Refused { hello });
        }
        // SAFETY: the plugin wrote it, and what it hands across lives until exit.
        match unsafe { PeerPort::new(plugin) } {
            Ok(port) => {
                conn.set_transport(port);
                let connection = conn.connection();
                Ok(Connected { connection, hello })
            }
            Err(why) => {
                // Its port cannot be used, not even to close.
                conn.close();
                Err(ConnectError::Broken(why.to_string()))
            }
        }
    }
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Entry")
    }
}

/// What a library exports for the plugin `P`. Use
/// [`export_plugin!`](crate::export_plugin).
///
/// # Safety
/// As the header has it for `heph_plugin_connect`.
pub unsafe extern "C" fn accept<P: Plugin>(
    hello: *const HephMsg,
    host: HephPort,
    reply: *mut HephMsg,
    plugin: *mut HephPort,
) -> i32 {
    // SAFETY: the host's hello is valid until this returns.
    let hello: &HephMsg = unsafe { &*hello };
    // SAFETY: as above.
    let hello = unsafe { msg::borrow(hello.data, hello.len) }.ok_or("its hello has no memory");
    // SAFETY: what the host hands across lives until the process exits.
    let host = unsafe { PeerPort::new(host) };
    // A `refuse` that panics leaves the refusal without words.
    let refuse = |why: &str| (guarded(|| P::refuse(why)).unwrap_or_default(), None);
    let (hello, open) = match hello.and_then(|hello| Ok((hello, host?))) {
        Err(why) => refuse(&format!("this heph is broken: {why}")),
        Ok((hello, host)) => match guarded(|| P::accept(hello, LAYER, host.functions())) {
            Ok(Answer { hello, root }) => (hello, root.map(|root| (root, host))),
            Err(panic) => refuse(&format!(
                "the plugin panicked while it was connecting: {panic}"
            )),
        },
    };
    let status = match open {
        Some((root, host)) => {
            let conn = Conn::open(End::Plugin, root, P::error);
            conn.set_transport(host);
            // SAFETY: `*plugin` is the host's, and written only with 0.
            unsafe { plugin.write(port::serve(conn)) };
            0
        }
        None => 1,
    };
    // SAFETY: the host zeroed `*reply`, and it is filled either way.
    unsafe { msg::write(reply, RawReply::new(Status::OK, hello.into(), Vec::new())) };
    status
}

/// Exports `heph_plugin_connect` for a [`Plugin`](crate::link::Plugin). Once per
/// library.
#[macro_export]
macro_rules! export_plugin {
    ($plugin:ty) => {
        /// # Safety
        /// As `heph_plugin.h` has it.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn heph_plugin_connect(
            hello: *const $crate::capi::raw::HephMsg,
            host: $crate::capi::raw::HephPort,
            reply: *mut $crate::capi::raw::HephMsg,
            plugin: *mut $crate::capi::raw::HephPort,
        ) -> i32 {
            // SAFETY: the same contract, passed on.
            unsafe { $crate::capi::accept::<$plugin>(hello, host, reply, plugin) }
        }
    };
}
