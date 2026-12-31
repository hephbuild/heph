//! Serves heph's calls to a host that passes on the messages between heph and its guests. The author
//! provides the root of each guest, and nothing here reads the messages that go through it.

use super::components::Components;
use super::drops::Held;
use super::host::{answer, files, json, reads_files};
use super::runtime::{self, Component};
use anyhow::Context as _;
use futures::future::{Either, select};
use host_api::{GuestEnd, HephEnd, Relay, RelayInfo};
use hplugin::error::CancelledError;
use plugin_abi::link::{self, Object, Peer};
use plugin_abi::protocol::ops::host;
use plugin_abi::protocol::{PluginProtocol, pb};
use plugin_abi::session::{self, Cx, Own, Refs, Remote};
use std::pin::pin;
use std::sync::Arc;

/// Wraps heph's root ([`HephEnd::root`]) for a guest that the host reaches over a connection of its
/// own. The result passes everything on. An object that comes back to its owner is the original
/// object again.
pub fn pass_heph_on(root: Arc<link::Remote>) -> Arc<dyn Object> {
    link::relay::pass_on(root, encode_error)
}

/// Like [`pass_heph_on`], for the root of such a guest. The result goes into [`GuestEnd::root`]. `open`
/// is dropped when the guest ends, so put the connection there, and everything else that must end with
/// the guest. heph waits for that drop, so the drop must not wait for anything.
pub fn pass_guest_on(root: Peer, open: impl Send + Sync + 'static) -> Arc<dyn Object> {
    link::relay::pass_on_to(root, open, encode_error)
}

/// Encodes an error in the form that the protocol uses. Use it for a [`link::Refusal::Error`], and give
/// it to the connection to a guest. Report the death of a guest with it too: any other refusal would
/// say that the host has died.
pub fn encode_error(text: &str) -> Vec<u8> {
    session::encode_error::<PluginProtocol>(text)
}

pub(super) fn name(relay: &dyn Relay) -> String {
    relay.info().name
}

pub(super) fn serve(relay: Arc<dyn Relay>, to: &mut Components<'_>) -> anyhow::Result<()> {
    let (name, info, of) = to.made("host", "info", || {
        let info = relay.info().checked()?;
        Ok((info.name.clone(), info))
    })?;
    reads_files(&name, to)?;
    let decl = decl(info);
    let relay = Held::new(&of, "drop", relay);
    let entry = host::Entry::new(name, Served { relay, of });
    to.add(decl, &host::ABILITIES, entry.serve(to.features()))
}

fn decl(info: RelayInfo) -> pb::HostDecl {
    pb::HostDecl {
        // The relay does not read the messages, so it also runs kinds that a later heph adds.
        runs: Some(pb::host_decl::EveryKind::default().into()),
        answers_for_guests: Some(false),
        requires_summary: Some(info.requires_summary),
        carries: info.carries,
        ..Default::default()
    }
}

struct Served {
    relay: Held<Arc<dyn Relay>>,
    of: Component,
}

impl Served {
    /// Each call gets its own `Held`. Otherwise a call could drop the author's host on a thread of heph.
    fn relay(&self) -> Held<Arc<dyn Relay>> {
        Held::new(&self.of, "drop", self.relay.clone())
    }
}

impl host::Host for Served {
    type Abilities = ();

    async fn check_requires(
        &self,
        request: pb::CheckRequiresRequest,
        _: Cx,
    ) -> anyhow::Result<pb::CheckRequiresReply> {
        let plugin = request.plugin.context("CheckRequiresRequest.plugin")?;
        let requires = json(request.requires, "CheckRequiresRequest.requires")?;
        let (relay, key) = (self.relay(), plugin.clone());
        let check = move || Ok(relay.check_requires(&plugin, &requires));
        let said = runtime::waits(&self.of, "check_requires", key, check).await?;
        Ok(pb::CheckRequiresReply {
            answer: Some(answer(said)),
            ..Default::default()
        })
    }

    async fn open(
        &self,
        mut request: pb::OpenRequest,
        mut refs: Refs,
        cx: Cx,
    ) -> anyhow::Result<(pb::OpenReply, Refs)> {
        let heph = refs.take(request.heph).and_then(Remote::into_link);
        let heph = Arc::new(heph.context("heph's end of the guest")?);
        let hello = request.hello.take().context("OpenRequest.hello")?;
        let key = request.plugin.clone().unwrap_or_default();
        let read = move || files(request);
        let files = runtime::waits(&self.of, "open", key.clone(), read).await?;
        let (relay, heph) = (self.relay(), HephEnd::new(hello, heph));
        // If heph drops or cancels this call, the author's future ends too.
        let opened = runtime::spawn(&self.of, "open", key, async move {
            let opened = relay.open(files, heph);
            match select(opened, pin!(cx.cancelled())).await {
                Either::Left((opened, _)) => opened,
                Either::Right(_) => Err(CancelledError.into()),
            }
        });
        let GuestEnd { hello, root, .. } = opened.await?;
        let mut refs = Refs::default();
        let reply = pb::OpenReply {
            hello: Some(hello),
            root: root.map(|root| refs.push(Own::from(root))),
            ..Default::default()
        };
        Ok((reply, refs))
    }
}

#[cfg(test)]
mod tests;
