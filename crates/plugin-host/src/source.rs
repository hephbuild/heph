//! A plugin's credential source, as heph's own [`CredentialSource`].

use crate::call::{Caller, Stops};
use crate::load::Created;
use anyhow::{Context as _, ensure};
use futures::StreamExt as _;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use hplugin::credential::source::{
    Acquired, CredentialSource, EnvLookup, HostRefusal, LoginContext, LoginRequest,
    MaterialKindDecl, ProbeOutcome, SignIn, SignInDecl, SignInReport, SignInStatus, SourceContext,
    Yield,
};
use hplugin::diagnostic::Stage;
use hplugin::error::CancelledError;
use plugin_abi::convert1::credential::source as convert;
use plugin_abi::feature::Absent;
use plugin_abi::op::{Op, ReplyIn};
use plugin_abi::protocol::features::CREDENTIAL_SOURCE_SIGN_IN;
use plugin_abi::protocol::ops::{source, source_cx};
use plugin_abi::protocol::pb;
use plugin_abi::session::{Cx, Pending, Refs, Session};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub(crate) fn remote(
    created: Created,
    _: pb::SourceDecl,
) -> anyhow::Result<Arc<dyn CredentialSource>> {
    let Created {
        name,
        remote,
        caller,
    } = created;
    Ok(Arc::new(RemoteSource {
        name,
        handle: source::Handle::new(remote),
        caller,
    }))
}

/// For whoever asks a source to sign in that said it can't, or whose plugin is too old to say.
fn unasked(ability: Absent) -> anyhow::Error {
    anyhow::Error::msg(ability)
}

/// What answers the questions of one call.
#[derive(Clone, Copy)]
struct Lent<'c> {
    source: &'c dyn SourceContext,
    /// `None` outside of `heph auth login`.
    login: Option<&'c dyn LoginContext>,
}

impl<'c> Lent<'c> {
    /// Only a login has what `what` needs.
    fn login(self, what: &str) -> anyhow::Result<&'c dyn LoginContext> {
        let what = || what.to_owned();
        let refused = || HostRefusal::OutsideLogin { what: what() }.into();
        self.login.ok_or_else(refused)
    }
}

/// What a source asked, to be answered beside its op. An error ends the op.
type Question = Box<dyn for<'c> FnOnce(Lent<'c>) -> BoxFuture<'c, anyhow::Result<()>> + Send>;

const OVER: &str = "a credential source asked heph after its call had ended";

/// What a source may ask, for one call. The plugin may keep it for longer.
struct Asks {
    env: Arc<dyn EnvLookup>,
    asked: mpsc::UnboundedSender<Question>,
    /// The user may end a sign-in, and a request the command that heph runs for a source.
    stops: Stops,
}

impl Asks {
    /// Has `answer` made where the call waits, which has the source's context. `stop` is the
    /// plugin's wish to end this question alone, as its drop does.
    async fn ask<T, F>(&self, stop: impl Future + Send, answer: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: for<'c> FnOnce(Lent<'c>) -> BoxFuture<'c, anyhow::Result<T>> + Send + 'static,
    {
        let (mut to, reply) = oneshot::channel();
        let question: Question = Box::new(move |ctx| {
            Box::pin(async move {
                let answer = tokio::select! {
                    // A refusal that is there ends the op, whatever the plugin wants by now.
                    biased;
                    answer = answer(ctx) => answer,
                    // The plugin has no more use for this question: its command ends too.
                    () = to.closed() => return Ok(()),
                };
                match answer {
                    Err(why) if hcore::hmemoizer::find::<HostRefusal>(&why).is_some() => Err(why),
                    answer => {
                        drop(to.send(answer));
                        Ok(())
                    }
                }
            })
        });
        self.asked.send(question).ok().context(OVER)?;
        tokio::select! {
            biased;
            answer = reply => self.stops.told_by_heph(answer.ok().context(OVER)?),
            // The plugin's own cancel, which is not counted.
            _ = stop => Err(CancelledError.into()),
        }
    }
}

impl source_cx::SourceCx for Asks {
    fn env(&self, request: pb::EnvRequest, _: Cx) -> anyhow::Result<pb::EnvReply> {
        let name = convert::env_request_from_pb(request)?;
        // It is answered here and not where the call waits, so nothing else would notice.
        ensure!(!self.asked.is_closed(), OVER);
        Ok(convert::env_reply_to_pb(self.env.get(&name)))
    }

    async fn resolves(
        &self,
        request: pb::ResolvesRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::ResolvesReply> {
        let (program, runner) = convert::resolves_request_from_pb(request)?;
        let missing = self.ask(cx.cancelled(), move |ctx| {
            Box::pin(async move { ctx.source.resolves(&program, runner.as_deref()).await })
        });
        Ok(convert::resolves_reply_to_pb(missing.await?))
    }

    async fn run_command(
        &self,
        request: pb::RunCommandRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::RunCommandReply> {
        let command = convert::run_command_request_from_pb(request)?;
        let output = self.ask(cx.cancelled(), move |ctx| ctx.source.run_command(command));
        Ok(convert::run_command_reply_to_pb(output.await?))
    }

    async fn run_interactive(
        &self,
        request: pb::RunInteractiveRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::RunInteractiveReply> {
        let command = convert::run_interactive_request_from_pb(request)?;
        let end = self.ask(cx.cancelled(), move |ctx| {
            Box::pin(async move {
                let login = ctx.login("run_interactive")?;
                login.run_interactive(command).await
            })
        });
        Ok(convert::run_interactive_reply_to_pb(end.await?))
    }

    async fn choose(&self, request: pb::ChooseRequest, cx: Cx) -> anyhow::Result<pb::ChooseReply> {
        let choice = convert::choose_request_from_pb(request)?;
        let chosen = self.ask(cx.cancelled(), move |ctx| {
            Box::pin(async move { ctx.login("choose")?.choose(choice).await })
        });
        Ok(convert::choose_reply_to_pb(chosen.await?))
    }

    async fn choice(&self, request: pb::ChoiceRequest, cx: Cx) -> anyhow::Result<pb::ChoiceReply> {
        let (id, scope) = convert::choice_request_from_pb(request)?;
        let value = self.ask(cx.cancelled(), move |ctx| {
            Box::pin(async move { ctx.source.choice(&id, &scope).await })
        });
        Ok(convert::choice_reply_to_pb(value.await?))
    }

    async fn state_read(
        &self,
        request: pb::StateReadRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::StateReadReply> {
        let path = convert::state_read_request_from_pb(request)?;
        let content = self.ask(cx.cancelled(), move |ctx| {
            Box::pin(async move { ctx.source.state_read(&path).await })
        });
        Ok(convert::state_read_reply_to_pb(content.await?))
    }

    async fn state_write(
        &self,
        request: pb::StateWriteRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::StateWriteReply> {
        let (path, content) = convert::state_write_request_from_pb(request)?;
        self.ask(cx.cancelled(), move |ctx| {
            Box::pin(async move { ctx.source.state_write(&path, &content).await })
        })
        .await?;
        Ok(pb::StateWriteReply::default())
    }

    async fn state_remove(
        &self,
        request: pb::StateRemoveRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::StateRemoveReply> {
        let path = convert::state_remove_request_from_pb(request)?;
        self.ask(cx.cancelled(), move |ctx| {
            Box::pin(async move { ctx.source.state_remove(&path).await })
        })
        .await?;
        Ok(pb::StateRemoveReply::default())
    }
}

/// Nothing asks a source to stop but dropping the call.
struct RemoteSource {
    name: String,
    // Before `caller`, whose drop can close the connection.
    handle: source::Handle,
    caller: Caller,
}

impl RemoteSource {
    /// A call at run, during which the source may ask what `ctx` answers. `start` gets the context for
    /// its request, and the objects that go with it; `read` has the reply. An error says of which
    /// source it is, and `during` what.
    async fn call<O: Op<Session>, T>(
        &self,
        during: &str,
        ctx: Lent<'_>,
        start: impl FnOnce(&convert::Context, Refs) -> anyhow::Result<Pending<O>> + Send,
        read: impl FnOnce(ReplyIn<O, Session>) -> anyhow::Result<T> + Send,
    ) -> anyhow::Result<T> {
        let stops = Stops::default();
        let asked = stops.begin();
        let reply = self.replied(ctx, stops, start).await;
        let answer = reply.and_then(read);
        self.done(Stage::Run, asked.stopped(), answer)
            .with_context(|| {
                let plugin = &self.caller.plugin;
                format!("credential source `{plugin}.{}` during {during}", self.name)
            })
    }

    /// The reply of a call that begins with `start`, once heph has answered from `ctx` what it asks.
    async fn replied<O: Op<Session>>(
        &self,
        ctx: Lent<'_>,
        stops: Stops,
        start: impl FnOnce(&convert::Context, Refs) -> anyhow::Result<Pending<O>> + Send,
    ) -> anyhow::Result<ReplyIn<O, Session>> {
        let (asked, mut questions) = mpsc::unbounded_channel();
        let served = Arc::new(Asks {
            env: ctx.source.env_lookup(),
            asked,
            stops,
        });
        let mut refs = Refs::default();
        let own = self
            .caller
            .open
            .line()
            .serve(move |arrived| source_cx::route(&served, arrived));
        let context = convert::Context {
            cx: refs.push(own),
            state_dir: ctx.source.state_dir().map(Path::to_owned),
            kinds: ctx.source.kinds().to_vec(),
        };
        let mut pending = start(&context, refs)?;
        let mut open = FuturesUnordered::<BoxFuture<'_, anyhow::Result<()>>>::new();
        loop {
            tokio::select! {
                // A refusal wins over a reply that is there at the same time.
                biased;
                Some(answered) = open.next() => answered?,
                Some(question) = questions.recv() => open.push(question(ctx)),
                reply = &mut pending => return reply,
            }
        }
    }

    /// What became of a call at `stage`, also of one that heph could not make. heph `stopped` it if it
    /// answered a question of the source's with a cancel.
    fn done<T>(&self, stage: Stage, stopped: bool, answer: anyhow::Result<T>) -> anyhow::Result<T> {
        answer.map_err(|why| {
            // heph's own word, which is none of the plugin's failures.
            if hcore::hmemoizer::find::<HostRefusal>(&why).is_some() {
                return why;
            }
            self.caller.failed_as(why, stopped, stage, None)
        })
    }
}

#[async_trait::async_trait]
impl CredentialSource for RemoteSource {
    fn name(&self) -> &str {
        &self.name
    }

    async fn yields(
        &self,
        config: &serde_json::Value,
        kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        let asked = async {
            let request = convert::yields_request_to_pb(config, kinds)?;
            convert::yields_reply_from_pb(self.handle.yields(request).await?)
        };
        // It has nothing to ask with.
        self.done(Stage::Parse, false, asked.await)
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let start = |context: &convert::Context, refs| {
            let request = convert::probe_request_to_pb(context, config)?;
            Ok(self.handle.probe(request, refs))
        };
        let read = |reply| convert::probe_reply_from_pb(reply);
        self.call("probe", outside_login(ctx), start, read).await
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let start = |context: &convert::Context, refs| {
            let request = convert::acquire_request_to_pb(context, config)?;
            Ok(self.handle.acquire(request, refs))
        };
        let read = |reply| convert::acquire_reply_from_pb(reply);
        self.call("acquire", outside_login(ctx), start, read).await
    }

    /// Also there if nobody knows whether the source signs in, since the connection has no word for it:
    /// whoever asks for it anyway is told what to upgrade.
    fn sign_in(&self) -> Option<&dyn SignIn> {
        let connection = self.caller.open.line();
        let unknown = !connection.features().has(&CREDENTIAL_SOURCE_SIGN_IN);
        (unknown || self.handle.has_sign_in()).then_some(self as &dyn SignIn)
    }

    async fn sign_in_decl(&self, config: &serde_json::Value) -> anyhow::Result<Option<SignInDecl>> {
        if !self.handle.has_sign_in() {
            return Ok(None);
        }
        self.declared(config).await
    }
}

impl RemoteSource {
    /// Asks for what [`CredentialSource::sign_in_decl`] gives, whether or not the source can say it.
    async fn declared(&self, config: &serde_json::Value) -> anyhow::Result<Option<SignInDecl>> {
        let asked = async {
            let request = convert::describe_sign_in_request_to_pb(config)?;
            let reply = self
                .handle
                .describe_sign_in(request)
                .map_err(unasked)?
                .await?;
            Ok(convert::describe_sign_in_reply_from_pb(reply))
        };
        // It has nothing to ask with.
        self.done(Stage::Parse, false, asked.await)
    }
}

#[async_trait::async_trait]
impl SignIn for RemoteSource {
    async fn decl(&self, config: &serde_json::Value) -> anyhow::Result<SignInDecl> {
        let decl = self.declared(config).await?;
        decl.with_context(|| {
            let plugin = &self.caller.plugin;
            let name = &self.name;
            format!("credential source `{plugin}.{name}` doesn't sign in for this config")
        })
    }

    async fn login(
        &self,
        ctx: &dyn LoginContext,
        config: &serde_json::Value,
        req: LoginRequest,
    ) -> anyhow::Result<SignInReport> {
        let lent = Lent {
            source: ctx,
            login: Some(ctx),
        };
        let start = |context: &convert::Context, refs| {
            let request = convert::login_request_to_pb(context, config, req)?;
            self.handle.login(request, refs).map_err(unasked)
        };
        let read = |reply| convert::login_reply_from_pb(reply);
        self.call("login", lent, start, read).await
    }

    async fn status(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<SignInStatus> {
        let start = |context: &convert::Context, refs| {
            let request = convert::status_request_to_pb(context, config)?;
            self.handle.sign_in_status(request, refs).map_err(unasked)
        };
        let read = |reply| convert::status_reply_from_pb(reply);
        self.call("sign-in status", outside_login(ctx), start, read)
            .await
    }
}

fn outside_login(source: &dyn SourceContext) -> Lent<'_> {
    Lent {
        source,
        login: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::credential::source::{CommandOutput, CommandRequest};

    struct Nothing;

    #[async_trait::async_trait]
    impl SourceContext for Nothing {
        fn root(&self) -> &Path {
            Path::new("/")
        }

        fn env_lookup(&self) -> Arc<dyn EnvLookup> {
            Arc::new(|_: &str| None)
        }

        fn kinds(&self) -> &[MaterialKindDecl] {
            &[]
        }

        async fn resolves(&self, _: &str, _: Option<&str>) -> anyhow::Result<Option<String>> {
            Ok(None)
        }

        async fn run_command(&self, _: CommandRequest) -> anyhow::Result<CommandOutput> {
            std::future::pending().await
        }
    }

    /// A plugin may say that it has no more use for a question before it drops it. heph's own SDK
    /// only drops.
    #[tokio::test]
    async fn a_question_that_is_cancelled_ends_with_its_work() {
        let (asked, mut questions) = mpsc::unbounded_channel();
        let env = Nothing.env_lookup();
        let stops = Stops::default();
        let heard = stops.begin();
        let asks = Asks { env, asked, stops };
        let begun = Arc::new(tokio::sync::Notify::new());
        let begins = begun.clone();
        let reply = asks.ask::<(), _>(begun.notified(), move |_| {
            Box::pin(async move {
                begins.notify_one();
                std::future::pending().await
            })
        });
        // It ends although its work never does.
        let answered = async {
            let question = questions.recv().await.expect("a question");
            question(outside_login(&Nothing)).await
        };
        let (reply, ended) = tokio::join!(reply, answered);
        assert!(hplugin::error::is_cancelled(&reply.expect_err("cancelled")));
        ended.expect("the op goes on");
        assert!(!heard.stopped(), "it was the plugin's own cancel");
    }

    /// heph's own SDK gives a source nothing to ask this with. Another plugin may ask it anyway.
    #[tokio::test]
    async fn the_terminal_and_a_choice_are_refused_outside_a_login() {
        for what in ["run_interactive", "choose"] {
            let (asked, mut questions) = mpsc::unbounded_channel();
            let env = Nothing.env_lookup();
            let stops = Stops::default();
            let asks = Asks { env, asked, stops };
            let never = std::future::pending::<()>();
            let reply = asks.ask::<(), _>(never, move |ctx| {
                Box::pin(async move { ctx.login(what).map(drop) })
            });
            let answered = async {
                let question = questions.recv().await.expect("a question");
                let ended = question(outside_login(&Nothing)).await;
                ended.expect_err("the op ends with the refusal")
            };
            let (reply, refused) = tokio::join!(reply, answered);
            reply.expect_err("no answer");
            let what = what.to_owned();
            assert_eq!(
                refused.downcast_ref::<HostRefusal>(),
                Some(&HostRefusal::OutsideLogin { what }),
            );
        }
    }
}
