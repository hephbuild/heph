//! The assets that a plugin's own manifest lists, which heph gives to the plugin.

use super::connection::Connection;
use crate::files::PluginTree;
use anyhow::Context as _;
use futures::future::{Either, select};
use hcore::hasync::Cancellable;
use hplugin::error::CancelledError;
use plugin_abi::convert::asset::{asset_from_pb, asset_request_to_pb};
use plugin_abi::protocol::ops::heph::op;
use plugin_abi::protocol::pb;
use plugin_abi::session::Pending;
use plugin_abi::session::cancel::Reason;
use std::pin::pin;
use std::sync::Arc;

/// Reads the plugin's own assets. A component can keep this and use it later.
///
/// [`crate::files`] says what the plugin must do for heph's cache when it uses an asset.
#[derive(Clone)]
pub struct Assets(pub(super) Arc<Connection>);

impl std::fmt::Debug for Assets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Assets").finish_non_exhaustive()
    }
}

impl Assets {
    /// The asset that the manifest calls `name`. If heph does not have it yet, heph fetches it and
    /// checks it. Calls at the same time share one fetch. After a fetch that failed, the next call
    /// tries again.
    ///
    /// The future needs no runtime. The function that builds the plugin can therefore wait for it with
    /// `futures::executor::block_on`.
    ///
    /// Dropping the future ends the wait. It also ends the fetch, if no other call waits for it.
    pub async fn asset(&self, name: &str) -> anyhow::Result<PluginTree> {
        let answer = self.ask(name)?.await?;
        tree(name, answer)
    }

    /// As [`asset`](Self::asset), but it stops when `ctoken` is cancelled. It then fails with a
    /// [`CancelledError`], and heph has stopped work on the call.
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
        // The answer arrives when heph has ended the call. Wait for that, and ignore what it says.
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
