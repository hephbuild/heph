//! What a call of heph's needs, whatever kind of component it is to.

use super::runtime::{self, Component};
use futures::future::select;
use hcore::hasync::{Cancellable, StdCancellationToken};
use hmodel::htaddr::Addr;
use plugin_abi::protocol::pb;
use plugin_abi::session::Cx;
use plugin_abi::session::cancel::Reason;
use std::fmt::Display;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

/// The caller's wish to stop, as the author's code looks at it: it has cancelled the call, or dropped it
/// before there was an answer. Only [`spawn`] makes one.
#[derive(Clone)]
pub(super) struct Stop {
    /// Of the call.
    pub(super) cx: Cx,
    dropped: StdCancellationToken,
}

impl Cancellable for Stop {
    fn is_cancelled(&self) -> bool {
        self.cx.cancel_reason().is_some() || self.dropped.is_cancelled()
    }

    fn timed_out(&self) -> bool {
        self.cx.cancel_reason() == Some(Reason::Timeout)
    }

    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            let dropped = std::pin::pin!(async {
                self.dropped.cancelled().await;
                once_more().await;
            });
            select(self.cx.cancelled(), dropped).await;
        })
    }

    fn clone_arc(&self) -> Arc<dyn Cancellable + Send + Sync> {
        Arc::new(self.clone())
    }
}

/// Waits for the next poll. The body of a dropped call has none, so it ends where it waits for its token,
/// as it does at any other await. Everybody else goes on: what the body has started beside itself, and the
/// body if it waits in `block_in_place`.
fn once_more() -> impl Future<Output = ()> {
    let mut polled = false;
    poll_fn(move |cx| {
        if std::mem::replace(&mut polled, true) {
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
}

/// Of a call without an answer yet: cancels its token when it is dropped.
struct Unanswered(Option<StdCancellationToken>);

impl Unanswered {
    fn answered(mut self) {
        self.0 = None;
    }
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if let Some(dropped) = &self.0 {
            dropped.cancel();
        }
    }
}

/// [`runtime::spawn`] for an op whose author's code gets a token, which `body` hands to it.
///
/// heph sends no cancel for a call that it drops. What the author's code has started beside itself, a
/// program for one, goes on without it, and has only the token to stop by. The drop itself cancels that:
/// the body may be waiting in `block_in_place`, where nothing else reaches it. After an answer nothing
/// does: what the author's code leaves behind then is there on purpose.
pub(super) fn spawn<T, F>(
    of: &Component,
    op: &'static str,
    key: impl Display + Send,
    cx: Cx,
    body: impl FnOnce(Stop) -> F,
) -> impl Future<Output = anyhow::Result<T>> + Send
where
    T: Send + 'static,
    F: Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let dropped = StdCancellationToken::new();
    let unanswered = Unanswered(Some(dropped.clone()));
    let answer = runtime::spawn(of, op, key, body(Stop { cx, dropped }));
    // Dropped, this ends the body first (`answer`) and cancels its token then, which `once_more` needs.
    async move {
        let answer = answer.await;
        unanswered.answered();
        answer
    }
}

/// An address to send, not copied.
pub(super) fn addr_view(addr: &Addr) -> pb::AddrView<'_> {
    let args = addr.args.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    pb::AddrView {
        package: Some(addr.package.as_str()),
        name: Some(&addr.name),
        args: args.collect(),
        ..Default::default()
    }
}
