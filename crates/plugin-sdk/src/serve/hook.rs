//! Serves heph's calls to a hook.

use super::components::Components;
use super::drops::Held;
use super::runtime::{self, Component};
use anyhow::ensure;
use hcore::events::BuildEvent;
use hplugin::hook::Hook;
use plugin_abi::convert::event::events_request_from_pb;
use plugin_abi::limits::EVENTS_MAX;
use plugin_abi::protocol::ops::hook;
use plugin_abi::protocol::pb;
use plugin_abi::session::Cx;
use std::sync::Arc;
use tokio::task::block_in_place;

pub(super) fn serve(hook: Arc<dyn Hook>, to: &mut Components<'_>) -> anyhow::Result<()> {
    let (name, of) = to.named("hook", || Ok(hook.name()))?;
    let hook = Held::new(&of, "drop", hook);
    let entry = hook::Entry::new(name, Served { hook, of });
    let decl = pb::HookDecl::default();
    to.add(decl, &hook::ABILITIES, entry.serve(to.features()))
}

/// heph waits for each reply before it makes the next call, and makes no call after a panic.
struct Served {
    hook: Held<Arc<dyn Hook>>,
    of: Component,
}

impl hook::Hook for Served {
    type Abilities = ();

    async fn events(&self, request: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
        let hook = self.hook.clone();
        let body = async move {
            let events = heard(request)?;
            // The author's code may wait for a file or a process.
            block_in_place(|| events.iter().for_each(|event| hook.on_event(event)));
            Ok(pb::EventsReply::default())
        };
        runtime::spawn(&self.of, "on_event", "", body).await
    }

    async fn close(&self, _: pb::CloseRequest, _: Cx) -> anyhow::Result<pb::CloseReply> {
        let hook = self.hook.clone();
        let body = async move {
            block_in_place(|| hook.on_close());
            hook.drain().await;
            Ok(pb::CloseReply::default())
        };
        runtime::spawn(&self.of, "on_close", "", body).await
    }
}

fn heard(request: pb::EventsRequest) -> anyhow::Result<Vec<BuildEvent>> {
    let count = request.events.len();
    ensure!(
        count <= EVENTS_MAX,
        "heph tells a hook {count} events at once, and may tell {EVENTS_MAX}"
    );
    Ok(events_request_from_pb(request))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn too_many_events_at_once_are_refused() {
        // An event without a kind is left out, so the result is empty.
        let told = |count| {
            heard(pb::EventsRequest {
                events: vec![pb::BuildEvent::default(); count],
                ..Default::default()
            })
        };
        assert!(told(EVENTS_MAX).expect("as many as may be").is_empty());
        assert_eq!(
            told(EVENTS_MAX + 1).expect_err("too many").to_string(),
            "heph tells a hook 1025 events at once, and may tell 1024"
        );
    }
}
