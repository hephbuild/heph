//! The files that a plugin's own manifest lists, as heph hands them over.

use super::connection::Connection;
use crate::files::PluginTree;
use anyhow::Context as _;
use futures::future::{Either, select};
use hcore::hasync::Cancellable;
use hplugin::error::CancelledError;
use plugin_abi::convert1::asset::{asset_from_pb, asset_request_to_pb};
use plugin_abi::protocol::ops::heph::op;
use plugin_abi::protocol::pb;
use plugin_abi::session::Pending;
use plugin_abi::session::cancel::Reason;
use std::pin::pin;
use std::sync::Arc;

/// Reads the plugin's own assets, for a component to keep.
///
/// What the plugin then owes heph's cache is in [`crate::files`].
#[derive(Clone)]
pub struct Assets(pub(super) Arc<Connection>);

impl std::fmt::Debug for Assets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Assets").finish_non_exhaustive()
    }
}

impl Assets {
    /// The asset `name`, as the manifest names it. heph fetches it first if nobody has yet, once for
    /// all who ask at the same time, and checks it. A fetch that failed is tried again by the next call.
    ///
    /// It needs no runtime, so it can be waited for while the plugin is built too, with
    /// `futures::executor::block_on`.
    ///
    /// Dropping this ends the wait, and the fetch if nobody else waits for it.
    pub async fn asset(&self, name: &str) -> anyhow::Result<PluginTree> {
        let answer = self.ask(name)?.await?;
        tree(name, answer)
    }

    /// [`asset`](Self::asset), until `ctoken` wants it to stop: it then fails with a
    /// [`CancelledError`], and heph no longer works on it.
    pub async fn asset_cancellable(
        &self,
        name: &str,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<PluginTree> {
        if ctoken.is_cancelled() {
            return Err(CancelledError.into());
        }
        let mut pending = self.ask(name)?;
        let cancelled = pin!(ctoken.cancelled());
        if let Either::Left((answer, _)) = select(&mut pending, cancelled).await {
            return tree(name, answer?);
        }
        pending.cancel(match ctoken.timed_out() {
            true => Reason::Timeout,
            false => Reason::Request,
        });
        // Whatever it is, nobody wants it any more. It comes once heph has let go of the call.
        drop(pending.await);
        Err(CancelledError.into())
    }

    fn ask(&self, name: &str) -> anyhow::Result<Pending<op::Asset>> {
        let asked = self.0.heph.asset(asset_request_to_pb(name));
        let asked = asked.map_err(anyhow::Error::msg);
        asked.with_context(|| format!("reading asset {name:?}"))
    }
}

fn tree(name: &str, answer: pb::AssetReply) -> anyhow::Result<PluginTree> {
    let asset = asset_from_pb(answer).with_context(|| format!("reading asset {name:?}"))?;
    PluginTree::from_asset(name, asset)
}
