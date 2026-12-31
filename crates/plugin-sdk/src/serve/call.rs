//! What every call from heph needs, for any kind of component.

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

/// The token that tells the author's code to stop. It is cancelled when the caller cancels the call, or
/// drops it before there is an answer. Only [`spawn`] makes one.
#[derive(Clone)]
pub(super) struct Stop {
    /// The context of the call.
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

/// Waits for the next poll.
///
/// The body of a dropped call gets no next poll. So when it waits for its token, it ends there, as it
/// does at any other await. Other waiters continue: the tasks that the body has started, and the body
/// itself if it waits inside `block_in_place`.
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

/// Exists while a call has no answer. Dropping it cancels the call's token.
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

/// [`runtime::spawn`] for an op whose author's code gets a cancellation token. `body` gets the token and
/// passes it on.
///
/// heph sends no cancel for a call that it drops, so the drop itself cancels the token. Only the token
/// can stop what the author's code has started, for example a program. It is also the only thing that
/// reaches a body that waits inside `block_in_place`.
///
/// After an answer, a drop does not cancel the token: what the author's code leaves running then is
/// left on purpose.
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
    // A drop of this future drops `answer` first, which ends the body, and then cancels the token.
    // `once_more` needs this order.
    async move {
        let answer = answer.await;
        unanswered.answered();
        answer
    }
}

/// The protocol's form of `addr`, which borrows its strings.
pub(super) fn addr_view(addr: &Addr) -> pb::AddrView<'_> {
    let args = addr.args.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    pb::AddrView {
        package: Some(addr.package.as_str()),
        name: Some(&addr.name),
        args: args.collect(),
        ..Default::default()
    }
}
