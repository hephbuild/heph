//! A plugin's hook, as heph's own [`Hook`].

use crate::call::Caller;
use crate::errors::blanked;
use crate::hold::ProcessHold;
use crate::load::Created;
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use hcore::events::BuildEvent;
use hplugin::diagnostic::Stage;
use hplugin::hook::Hook;
use plugin_abi::convert1::event::{event_to_pb, texts_mut};
use plugin_abi::limits::EVENTS_MAX;
use plugin_abi::protocol::ops::hook;
use plugin_abi::protocol::pb;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The next event, or `None` for the end.
type Told = Option<pb::BuildEvent>;

/// `hold`: what the plugin has started lives until the hook is closed.
pub(crate) fn remote(
    created: Created,
    _: pb::HookDecl,
    hold: ProcessHold,
) -> anyhow::Result<Arc<dyn Hook>> {
    let Created {
        name,
        remote,
        caller,
    } = created;
    let (tell, told) = unbounded_channel();
    let closed = Arc::new(AtomicBool::new(false));
    let runtime = caller.runtime.clone();
    let delivery = Delivery {
        handle: hook::Handle::new(remote),
        name: name.clone(),
        closed: closed.clone(),
        told,
        caller,
        _hold: hold,
    };
    let delivered = runtime.spawn(delivery.run());
    Ok(Arc::new(RemoteHook {
        name,
        closed,
        tell,
        delivered: delivered.map(|_| ()).boxed().shared(),
    }))
}

/// heph's end of the queue. Dropping it ends the hook as [`Hook::drain`] does, without the wait.
struct RemoteHook {
    name: String,
    /// The hook hears nothing more: heph has ended it, or it has failed.
    closed: Arc<AtomicBool>,
    /// Without a cap, as `hook.proto` promises: neither does the build wait for a hook, nor does a
    /// hook miss an event because it is slow.
    tell: UnboundedSender<Told>,
    delivered: Shared<BoxFuture<'static, ()>>,
}

impl Hook for RemoteHook {
    fn name(&self) -> String {
        self.name.clone()
    }

    /// Every event of every target comes through here.
    fn on_event(&self, event: &BuildEvent) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        // Written on the emitter's own thread, before the queue: no emitter waits for another.
        if let Some(mut event) = event_to_pb(event) {
            // The engine has blanked what it knew when it wrote the text. This is the one place that
            // every event of a hook passes, whoever wrote it.
            let texts = texts_mut(&mut event);
            if !texts.is_empty() {
                blanked(|blank| blank.map(|blank| texts.into_iter().for_each(blank)));
            }
            // Nobody takes it once the hook is closed.
            let _unheard = self.tell.send(Some(event));
        }
    }

    /// One request has ended, and heph may have more. The hook's own close comes with the engine's end.
    fn on_close(&self) {}

    fn drain(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            if !self.closed.swap(true, Ordering::AcqRel) {
                let _unheard = self.tell.send(None);
            }
            self.delivered.clone().await;
        })
    }
}

/// The plugin's end of the queue, in a task of its own. The plugin runs for at least as long.
struct Delivery {
    // Before `caller`, whose drop can close the connection.
    handle: hook::Handle,
    name: String,
    closed: Arc<AtomicBool>,
    told: UnboundedReceiver<Told>,
    caller: Caller,
    _hold: ProcessHold,
}

impl Delivery {
    async fn run(mut self) {
        let Err(why) = self.deliver().await else {
            return;
        };
        // A hook fails by a panic, or with its whole plugin. Either way it is not asked again: half
        // of its state may be missing. What is still in the queue goes with it.
        self.closed.store(true, Ordering::Release);
        let why = self.caller.failed_by_itself(why, Stage::Run);
        tracing::warn!(
            plugin = &*self.caller.plugin,
            hook = self.name,
            error = %format_args!("{why:#}"),
            "a plugin's hook failed, and hears nothing more of what heph does"
        );
    }

    /// Everything up to the end, then the end.
    async fn deliver(&mut self) -> anyhow::Result<()> {
        let mut told = Vec::new();
        loop {
            // None at all once heph has dropped the hook.
            let count = self.told.recv_many(&mut told, EVENTS_MAX).await;
            let events: Vec<_> = told.drain(..).map_while(|event| event).collect();
            let ends = count == 0 || events.len() < count;
            if !events.is_empty() {
                let request = pb::EventsRequest {
                    events,
                    ..Default::default()
                };
                self.handle.events(request).await?;
            }
            if ends {
                break;
            }
        }
        self.handle.close(pb::CloseRequest::default()).await?;
        Ok(())
    }
}
