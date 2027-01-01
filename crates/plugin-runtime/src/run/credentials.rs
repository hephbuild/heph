//! What a run's driver asks the credentials of the run.

use super::OVER;
use crate::call::{Stop, work};
use anyhow::{Context as _, bail};
use hcore::hasync::Cancellable as _;
use hplugin::credential::CredentialHelper;
use hplugin::driver::CredentialMount;
use hplugin::error::CancelledError;
use plugin_abi::convert::run::Presented;
use plugin_abi::convert::run::ask::{
    AskCredential, ask_credential_from_pb, ask_credential_reply_to_pb,
};
use plugin_abi::protocol::pb;
use plugin_abi::session::Cx;
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, watch};

/// How many questions of one run are answered at once. The others wait.
const AT_ONCE: usize = 32;

/// The credentials that a run's driver can ask.
pub(super) struct Helpers {
    /// The runtime on which heph works for the plugin.
    on: Handle,
    /// By `CredentialMount.helper`.
    named: Vec<(String, CredentialHelper)>,
    /// `None` without any helper, because every run of a build pays for what is made here.
    limits: Option<Limits>,
}

struct Limits {
    slots: Arc<Semaphore>,
    /// Closed once the run is over. Nothing is ever sent.
    goes_on: watch::Receiver<()>,
}

impl Helpers {
    /// `mounts` as the plugin gets them, and what answers for them until the
    /// sender is dropped. A plugin that cannot ask gets them without a helper:
    /// a run is refused for a field that its plugin does not know.
    pub(super) fn of(
        mounts: Vec<CredentialMount>,
        can_ask: bool,
        on: &Handle,
    ) -> (Vec<Presented>, Self, Option<watch::Sender<()>>) {
        let mut named = Vec::new();
        let presented = mounts.into_iter().enumerate().map(|(at, mut mount)| {
            let helper = mount.helper.take().filter(|_| can_ask);
            let helper = helper.map(|helper| {
                let name = at.to_string();
                named.push((name.clone(), helper));
                name
            });
            Presented { mount, helper }
        });
        let presented = presented.collect();
        let (open, limits) = if named.is_empty() {
            (None, None)
        } else {
            let (open, goes_on) = watch::channel(());
            let slots = Arc::new(Semaphore::new(AT_ONCE));
            (Some(open), Some(Limits { slots, goes_on }))
        };
        let helpers = Self {
            on: on.clone(),
            named,
            limits,
        };
        (presented, helpers, open)
    }

    pub(super) async fn ask(
        &self,
        request: pb::AskCredentialRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::AskCredentialReply> {
        let AskCredential {
            helper,
            operation,
            input,
        } = ask_credential_from_pb(request)?;
        let named = self.named.iter().find(|(name, _)| *name == helper);
        let Some(((_, helper), limits)) = named.zip(self.limits.as_ref()) else {
            bail!("no credential of the run has the helper {helper:?}");
        };
        let (helper, slots) = (helper.clone(), limits.slots.clone());
        let mut goes_on = limits.goes_on.clone();
        let answer = work(&self.on, async move {
            let answer = async {
                let _slot = slots.acquire().await.context(OVER)?;
                helper.ask(operation.as_deref(), &input).await
            };
            let stop = Stop(cx);
            tokio::select! {
                biased;
                _closed = goes_on.changed() => bail!(OVER),
                () = stop.cancelled() => Err(CancelledError.into()),
                answer = answer => answer,
            }
        });
        Ok(ask_credential_reply_to_pb(answer.await?))
    }
}
