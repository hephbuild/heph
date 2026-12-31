//! What heph needs to call a plugin, and to work for it, whatever kind of component it calls.

use anyhow::Context as _;
use buffa::MessageView as _;
use futures::FutureExt as _;
use futures::future::{Either, select};
use hcore::hasync::Cancellable;
use hcore::hmemoizer::find;
use hmodel::htaddr::Addr;
use hplugin::diagnostic::Stage;
use hplugin::error::{CycleError, ProcessFailed, UpstreamFailed, is_cancelled};
use plugin_abi::agree::{Lacking, OffReason, PluginId};
use plugin_abi::chain::chain_frames;
use plugin_abi::convert::addr::addr_from_pb;
use plugin_abi::convert::diag::errors::{failed_call, lacking, without_missing};
use plugin_abi::feature::{Absent, Why};
use plugin_abi::op::{Op, OrStated, ReplyIn};
use plugin_abi::protocol::{features, pb};
use plugin_abi::session::cancel::Reason;
use plugin_abi::session::{Cx, Open, Pending, Session};
use std::any::Any;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::JoinHandle;

pub(crate) fn addr_from_view(addr: &pb::AddrView<'_>) -> anyhow::Result<Addr> {
    addr_from_pb(addr.to_owned_message()?)
}

/// Waits for `future` on this thread, for a caller that cannot await.
///
/// The plugin may need heph's threads for its answer. So if this thread is a worker of a runtime with
/// several threads, its other work goes to another thread.
pub(crate) fn wait_for<F: Future>(future: F) -> F::Output {
    let wait = || futures::executor::block_on(future);
    match Handle::try_current().map(|on| on.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(wait),
        _ => wait(),
    }
}

/// How long a plugin takes to start before heph says that it waits.
pub(crate) const STILL_STARTING: Duration = Duration::from_secs(10);

/// The start of a plugin. heph waits for it without a limit. No request exists yet that a user could
/// stop.
pub(crate) struct Starting {
    pub(crate) plugin: String,
    /// The host of a guest, as its manifest names it.
    pub(crate) host: Option<String>,
    /// After this time, heph's log says that the plugin is still starting.
    pub(crate) after: Duration,
    /// The runtime whose timer measures `after`.
    pub(crate) on: Handle,
}

impl Starting {
    /// [`wait_for`] one step of it.
    pub(crate) fn wait_for<F: Future>(&self, step: F) -> F::Output {
        let slow = {
            let _on = self.on.enter();
            tokio::time::sleep(self.after)
        };
        wait_for(async {
            let (mut step, slow) = (pin!(step), pin!(slow));
            if let Either::Left((done, _)) = select(&mut step, slow).await {
                return done;
            }
            let plugin = &self.plugin;
            match &self.host {
                Some(host) => tracing::info!("still starting plugin {plugin:?} on host {host:?}"),
                None => tracing::info!("still starting plugin {plugin:?}"),
            }
            step.await
        })
    }
}

/// A plugin that runs. Each of its components has one of these, in a field after its handle, so that
/// the handle is dropped first. Dropping the last one closes the connection.
#[derive(Clone)]
pub(crate) struct Caller {
    /// The plugin's name in heph's configuration.
    pub(crate) plugin: Arc<str>,
    /// The same with its version, for a refusal.
    pub(crate) id: Arc<PluginId>,
    pub(crate) open: Arc<Open>,
    /// Where heph works for the plugin.
    pub(crate) runtime: Handle,
}

impl Caller {
    /// Waits for the plugin's answer, even after `token` is cancelled: the plugin is told of that, and
    /// answers soon. A failure comes back in the form that [`Self::failed`] gives it.
    pub(crate) async fn answered<O: Op<Session>>(
        &self,
        pending: Pending<O>,
        token: &(dyn Cancellable + Send + Sync),
        stage: Stage,
        about: Option<&Addr>,
    ) -> anyhow::Result<ReplyIn<O, Session>> {
        self.answered_asking(pending, token, None, stage, about)
            .await
    }

    /// [`Self::answered`] for a call in which the plugin may have `asked` heph something.
    pub(crate) async fn answered_asking<O: Op<Session>>(
        &self,
        pending: Pending<O>,
        token: &(dyn Cancellable + Send + Sync),
        asked: Option<&Asked>,
        stage: Stage,
        about: Option<&Addr>,
    ) -> anyhow::Result<ReplyIn<O, Session>> {
        self.answered_or_stated(OrStated::cross(pending), token, asked, stage, about)
            .await
    }

    /// [`Self::answered_asking`] for an op of an ability that the component may not have.
    pub(crate) async fn answered_or_stated<O: Op<Session>>(
        &self,
        mut answer: OrStated<Pending<O>>,
        token: &(dyn Cancellable + Send + Sync),
        asked: Option<&Asked>,
        stage: Stage,
        about: Option<&Addr>,
    ) -> anyhow::Result<ReplyIn<O, Session>> {
        let answer = match select(&mut answer, token.cancelled()).await {
            Either::Left((answer, _)) => answer,
            Either::Right(_) => {
                if let Some(pending) = answer.crossing() {
                    pending.cancel(match token.timed_out() {
                        true => Reason::Timeout,
                        false => Reason::Request,
                    });
                }
                answer.await
            }
        };
        answer.map_err(|why| {
            let stopped = token.is_cancelled() || asked.is_some_and(Asked::stopped);
            let why = self.failed_as(why, stopped, stage, about);
            match asked {
                Some(asked) => asked.laid_to_its_cause(why),
                None => why,
            }
        })
    }

    /// The plugin's failure of a call that heph made at `stage` under `token`. `about` is the target, if
    /// the call was about one. heph adds the stage, the plugin's name and whether heph wanted the call
    /// to stop, because the plugin says none of these.
    pub(crate) fn failed(
        &self,
        why: anyhow::Error,
        token: &(dyn Cancellable + Send + Sync),
        stage: Stage,
        about: Option<&Addr>,
    ) -> anyhow::Error {
        self.failed_as(why, token.is_cancelled(), stage, about)
    }

    /// [`Self::failed`] for a kind of component that asks heph nothing and whose calls have no token.
    /// heph can only drop such a call.
    pub(crate) fn failed_by_itself(&self, why: anyhow::Error, stage: Stage) -> anyhow::Error {
        self.failed_as(why, false, stage, None)
    }

    /// The one rule for whose cancel it is, for every kind of component. A plugin that says `cancelled`
    /// is believed only if heph `stopped` the call: heph wanted the call to end, or answered a question
    /// that the plugin asked for the call with a cancel ([`Asked`]). Anything else is the plugin's own
    /// failure, in its words.
    pub(crate) fn failed_as(
        &self,
        why: anyhow::Error,
        stopped: bool,
        stage: Stage,
        about: Option<&Addr>,
    ) -> anyhow::Error {
        let why = match stopped {
            true => why,
            false => never_stopped(why),
        };
        let why = failed_call(why, stage, &self.plugin, about);
        let Some((addr, lacking)) = about.zip(lacking(&why)) else {
            return match stopped {
                // heph stopped the call, so the plugin has not failed, whatever it says.
                true => why,
                false => self.named(why),
            };
        };
        let lacking = self.said_of_switch(lacking);
        let refused = self.id.target_lacks(&addr.to_string(), lacking);
        // The refusal already says what is missing. The context around an `Absent` is only heph's own
        // name for the field, which means nothing to a user. The context that a plugin puts around
        // its own error stays.
        let rest = match why.is::<Absent>() {
            true => None,
            false => without_missing(why),
        };
        match rest {
            None => refused.into(),
            Some(rest) => rest.context(refused),
        }
    }

    /// How a message names the plugin: with its host if it is a guest.
    pub(crate) fn who(&self) -> String {
        let guest = self.id.as_guest();
        guest.unwrap_or_else(|| format!("plugin `{}`", self.plugin))
    }

    /// `why`, with the name of the guest that failed and of its host in front. A plugin that is no guest
    /// gets no name. Neither does a failure that is not the guest's fault: another target's failure, a
    /// cycle, or the exit of a process, which is mostly the user's own command. A cancelled call never
    /// comes here.
    ///
    /// heph adds no advice, whichever kind of component was called. The guest works and has answered
    /// with an error. That is an ordinary build failure about what the user has written, and only the
    /// guest's words can say what to do about it. The failures that heph words itself, of a start or a
    /// broken guest, end with advice ([`PluginId::failed`]).
    fn named(&self, why: anyhow::Error) -> anyhow::Error {
        let Some(guest) = self.id.as_guest() else {
            return why;
        };
        let elsewhere = find::<UpstreamFailed>(&why).is_some()
            || find::<CycleError>(&why).is_some()
            || find::<ProcessFailed>(&why).is_some();
        match elsewhere {
            true => why,
            false => why.context(guest),
        }
    }

    /// `lacking`, in heph's words if one of heph's own environment variables turns the feature off. The
    /// plugin doesn't know those variables, and can only say that heph, or the connection, lacks the
    /// feature.
    fn said_of_switch(&self, lacking: Lacking) -> Lacking {
        let off = self.open.agreement().off();
        let known = features::ALL.iter().find(|f| f.name == lacking.feature);
        let reason = known.and_then(|f| off.get(&(f.side, f.name.to_owned())));
        let Some((feature, OffReason::Switch(switch))) = known.copied().zip(reason) else {
            return lacking;
        };
        let why = Why::Switch(*switch);
        Lacking {
            text: Absent { feature, why }.to_string(),
            upgrade: None,
            ..lacking
        }
    }
}

/// The cancels and the failures of other targets that heph has answered with, to the questions that a
/// plugin asks through one object.
///
/// Functions and assets belong to the whole plugin. A cancel of one of those can't be assigned to one
/// call, so it is not counted.
///
/// Every call makes one of these, and few have anything to record. The box is allocated only for those.
#[derive(Clone, Default)]
pub(crate) struct Stops(Arc<OnceLock<Box<Told>>>);

#[derive(Default)]
struct Told {
    /// How many answers were a cancel of heph's own, such as a sign-in that the user ended.
    stops: AtomicUsize,
    /// The first failure of another target that heph answered with.
    upstream: OnceLock<UpstreamFailed>,
}

impl Stops {
    /// Records and returns `answer`, heph's answer to the question of `cx`. If the plugin cancelled its
    /// own question, nothing is recorded, because the cancel is not heph's.
    pub(crate) fn told<T>(&self, answer: anyhow::Result<T>, cx: &Cx) -> anyhow::Result<T> {
        match cx.cancel_reason() {
            None => self.told_by_heph(answer),
            Some(_) => answer,
        }
    }

    /// [`Self::told`] for an answer that is certainly heph's own, and not the result of the plugin
    /// cancelling its question.
    pub(crate) fn told_by_heph<T>(&self, answer: anyhow::Result<T>) -> anyhow::Result<T> {
        if let Err(why) = &answer {
            if is_cancelled(why) {
                let told = self.0.get_or_init(Box::default);
                told.stops.fetch_add(1, Ordering::Release);
            } else if let Some(upstream) = find::<UpstreamFailed>(why) {
                let told = self.0.get_or_init(Box::default);
                let _first = told.upstream.set(upstream.clone());
            }
        }
        answer
    }

    fn count(&self) -> usize {
        let told = self.0.get();
        told.map_or(0, |told| told.stops.load(Ordering::Acquire))
    }

    /// For a call that begins now. When several calls ask through one object, heph can't tell which call
    /// a question belongs to. So every call that waits while heph answers with a cancel counts as
    /// stopped.
    pub(crate) fn begin(&self) -> Asked {
        Asked {
            before: self.count(),
            stops: self.clone(),
        }
    }
}

/// What a plugin asks heph for one call.
#[derive(Clone)]
pub(crate) struct Asked {
    stops: Stops,
    before: usize,
}

impl Asked {
    /// Whether heph has answered with a cancel since the call began.
    pub(crate) fn stopped(&self) -> bool {
        self.stops.count() != self.before
    }

    /// `why`, the plugin's failure of the call, or the failure of another target if heph had answered the
    /// plugin with one. That failure is recorded already, and the plugin passes on only its text. If
    /// heph took the text for the plugin's own failure, it would report one more failure for each target
    /// that needed the answer.
    ///
    /// heph can't tell whether the plugin went on without that answer and then failed for another
    /// reason. The user then sees that reason in the debug log, and as a failure once the other target
    /// is fixed.
    fn laid_to_its_cause(&self, why: anyhow::Error) -> anyhow::Error {
        match self.stops.0.get().and_then(|told| told.upstream.get()) {
            Some(upstream) if !is_cancelled(&why) => {
                tracing::debug!(root = %upstream.root, error = %format!("{why:#}"), "a plugin's call failed after another target had");
                upstream.clone().into()
            }
            _ => why,
        }
    }
}

/// `why` as the failure of a call that heph never asked to stop. If it says that it was cancelled, only
/// its text is kept. If heph took it for its own cancel, the target's failure would go unreported.
pub(crate) fn never_stopped(why: anyhow::Error) -> anyhow::Error {
    match is_cancelled(&why) {
        true => chain_frames(&why, None).rebuild(),
        false => why,
    }
}

/// The plugin's cancel of what it asked heph for, as a token for heph's code. If the plugin drops the
/// call instead, the [`work`] ends with it.
pub(crate) struct Stop(pub(crate) Cx);

impl Cancellable for Stop {
    fn is_cancelled(&self) -> bool {
        self.0.cancel_reason().is_some()
    }

    fn timed_out(&self) -> bool {
        self.0.cancel_reason() == Some(Reason::Timeout)
    }

    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(self.0.cancelled().map(drop))
    }

    fn clone_arc(&self) -> Arc<dyn Cancellable + Send + Sync> {
        Arc::new(Self(self.0.clone()))
    }
}

/// heph's work for a plugin, on heph's own threads, because the plugin's threads have no access to
/// heph's runtime.
/// It ends when the plugin drops the call.
struct Task<T>(JoinHandle<anyhow::Result<T>>);

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts `body` at once. It is the work that an op of the plugin asks heph for.
pub(crate) fn work<T: Send + 'static, F>(
    on: &Handle,
    body: F,
) -> impl Future<Output = anyhow::Result<T>> + Send + use<T, F>
where
    F: Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let mut task = Task(hcore::hmemoizer::spawn_on_with_cycle_ctx(on, body));
    async move {
        let failed = match (&mut task.0).await {
            Ok(done) => return done,
            Err(failed) => failed,
        };
        // The message leaves out the task's number, which differs from run to run.
        match failed.try_into_panic() {
            Ok(panic) => Err(panicked(&*panic)),
            Err(ended) => Err(ended).context("heph's work for a plugin"),
        }
    }
}

/// Runs `body` on the plugin's own thread, for an op that is answered at once. A panic becomes the same
/// error as a panic in [`work`].
pub(crate) fn at_once<T>(body: impl FnOnce() -> T) -> anyhow::Result<T> {
    catch_unwind(AssertUnwindSafe(body)).map_err(|panic| panicked(&*panic))
}

fn panicked(panic: &(dyn Any + Send)) -> anyhow::Error {
    let text = hcore::panics::panic_text(panic);
    anyhow::anyhow!("heph panicked while it worked for a plugin: {text}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::oneshot::{Receiver, Sender, channel};
    use std::sync::Mutex;
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

    /// Hands on the first line that says that something is still starting.
    struct First(Mutex<Option<Sender<String>>>);

    struct Message(String);

    impl Visit for Message {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for First {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            let mut message = Message(String::new());
            event.record(&mut message);
            if message.0.starts_with("still starting") {
                let first = self.0.lock().expect("the line").take();
                let told = first.map(|first| first.send(message.0));
                assert_eq!(told, Some(Ok(())), "once, while the step waits");
            }
        }
    }

    /// The first step ends only once the log says that the plugin is still starting. A step that has
    /// already ended logs nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_start_is_named() {
        for (host, line) in [
            (None, "still starting plugin \"fmt\""),
            (
                Some("wasm.module"),
                "still starting plugin \"fmt\" on host \"wasm.module\"",
            ),
        ] {
            let starting = Starting {
                plugin: "fmt".to_owned(),
                host: host.map(ToOwned::to_owned),
                after: Duration::ZERO,
                on: Handle::current(),
            };
            let logged = |step: fn(&Starting, Receiver<String>) -> Option<String>| {
                let (first, waits) = channel();
                let first = First(Mutex::new(Some(first)));
                let subscriber = tracing_subscriber::registry().with(first);
                let on = tracing::Dispatch::new(subscriber);
                hcore::blocking::with_default(&on, || step(&starting, waits))
            };
            let slow = logged(|it, line| it.wait_for(line).ok());
            assert_eq!(slow.as_deref(), Some(line));
            let done = logged(|it, mut line| {
                it.wait_for(std::future::ready(()));
                line.try_recv().expect("nobody has ended it")
            });
            assert_eq!(done, None);
        }
    }
}
