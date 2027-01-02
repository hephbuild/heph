//! A plugin's exec runner, as heph's own [`ExecRunner`].

use crate::call::Caller;
use crate::load::Created;
use anyhow::Context as _;
use hexecrunner::SpecRewrite;
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::{ExecRunner, HostRoute, Network, RunnerCtx};
use hmodel::htaddr::Addr;
use hplugin::diagnostic::Stage;
use hplugin::error::CancelledError;
use plugin_abi::convert::runner as convert;
use plugin_abi::protocol::ops::runner;
use plugin_abi::protocol::pb;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;
use std::time::{Duration, Instant};

/// How long a runner has to end a call that heph wants stopped. heph then drops the call, which ends it
/// whatever the runner does.
const GRACE: Duration = Duration::from_secs(2);

/// How long a runner has to end the processes that it started. heph then drops this call too, so that
/// the connection can close, which kills the processes that are left.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(10);

pub(crate) fn remote(
    created: Created,
    decl: pb::RunnerDecl,
) -> anyhow::Result<Arc<dyn ExecRunner>> {
    let Created {
        name,
        remote,
        caller,
    } = created;
    Ok(Arc::new(RemoteRunner {
        name,
        declared: convert::runner_decl_from_pb(decl),
        handle: runner::Handle::new(remote),
        ended: AtomicBool::new(false),
        caller,
    }))
}

struct RemoteRunner {
    /// The name that the plugin declares, without the plugin's own name in front. A `runner.json` uses
    /// this form.
    name: String,
    declared: convert::Declared,
    // Before `caller`, whose drop can close the connection.
    handle: runner::Handle,
    ended: AtomicBool,
    caller: Caller,
}

impl RemoteRunner {
    /// Waits for `asked`. Once the run is stopped, the runner has [`GRACE`] left to answer.
    async fn at_most<T>(
        &self,
        ctx: &RunnerCtx<'_>,
        asked: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let stopped = async {
            ctx.ctoken.cancelled().await;
            // A plugin's driver may be the one that waits here, on a thread without heph's timers.
            let grace = {
                let _heph = self.caller.runtime.enter();
                tokio::time::sleep(GRACE)
            };
            grace.await;
        };
        tokio::select! {
            biased;
            answer = asked => answer,
            // Dropping `asked` drops the call in the plugin too.
            () = stopped => Err(CancelledError.into()),
        }
    }

    async fn prepared(
        &self,
        ctx: &RunnerCtx<'_>,
        mut command: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        convert::drop_unnameable(&mut command.env);
        // An error here is heph's own, because the runner has not been asked yet.
        let environment = convert::Environment::of(ctx)?;
        let addr = environment.addr.clone();
        let request = convert::prepare_to_pb(convert::Prepare {
            request_id: ctx.request_id.map(str::to_owned),
            environment,
            command,
            tty: ctx.tty,
        })?;
        let pending = self.handle.prepare(request);
        let asked = self
            .caller
            .answered(pending, ctx.ctoken, Stage::Run, Some(&addr));
        let reply = self.at_most(ctx, asked).await?;
        convert::prepare_reply_from_pb(reply).map_err(|why| self.refused(why, ctx, &addr))
    }

    async fn route(
        &self,
        ctx: &RunnerCtx<'_>,
        endpoint: &ClientEndpoint,
    ) -> anyhow::Result<ClientRoute> {
        let environment = convert::Environment::of(ctx)?;
        let addr = environment.addr.clone();
        let request = convert::host_route_to_pb(convert::HostRoute {
            environment,
            endpoint: endpoint.clone(),
        })?;
        let route = self.handle.host_route(request);
        let asked =
            self.caller
                .answered_or_stated(route, ctx.ctoken, None, Stage::Run, Some(&addr));
        let reply = self.at_most(ctx, asked).await?;
        convert::host_route_reply_from_pb(reply).map_err(|why| self.refused(why, ctx, &addr))
    }

    /// Waits until the environment is there. A runner without the ability starts it in `prepare`.
    async fn started(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<()> {
        let environment = convert::Environment::of(ctx)?;
        let addr = environment.addr.clone();
        let start = self.handle.start(convert::start_to_pb(environment)?);
        let asked =
            self.caller
                .answered_or_stated(start, ctx.ctoken, None, Stage::Run, Some(&addr));
        self.at_most(ctx, asked).await?;
        Ok(())
    }

    /// On which machine the commands run. A runner that does not say is named with its plugin.
    async fn whose_network(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
        let environment = convert::Environment::of(ctx)?;
        let addr = environment.addr.clone();
        let network = self.handle.network(convert::network_to_pb(environment)?);
        let asked =
            self.caller
                .answered_or_stated(network, ctx.ctoken, None, Stage::Run, Some(&addr));
        let reply = self.at_most(ctx, asked).await?;
        let network =
            convert::network_reply_from_pb(reply).map_err(|why| self.refused(why, ctx, &addr))?;
        Ok(match network {
            Network::Unknown { reason } => Network::unknown(format!(
                "the exec runner `{}` of the {} does not say on which machine its commands \
                 run: {reason}",
                self.name,
                self.caller.who()
            )),
            known => known,
        })
    }

    /// The error for an answer that heph does not accept. It is the runner's failure, like an error that
    /// the runner returns.
    fn refused(&self, why: anyhow::Error, ctx: &RunnerCtx<'_>, addr: &Addr) -> anyhow::Error {
        self.caller.failed(why, ctx.ctoken, Stage::Run, Some(addr))
    }
}

#[async_trait::async_trait]
impl ExecRunner for RemoteRunner {
    fn name(&self) -> &str {
        &self.name
    }

    fn supplies_environment(&self) -> bool {
        self.declared.supplies_environment
    }

    fn pins_presented_files(&self) -> bool {
        self.declared.pins_presented_files
    }

    async fn prepare(
        &self,
        ctx: &RunnerCtx<'_>,
        command: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        let prepared = self.prepared(ctx, command).await;
        prepared.with_context(|| format!("exec runner {}: preparing", ctx.addr))
    }

    /// Returned even for a runner that lacks this ability. The call then fails with the reason that the
    /// protocol gives for the missing ability.
    fn host_route(&self) -> Option<&dyn HostRoute> {
        Some(self)
    }

    async fn start(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<()> {
        let started = self.started(ctx).await;
        started.with_context(|| format!("exec runner {}: starting", ctx.addr))
    }

    async fn network(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
        self.whose_network(ctx).await.with_context(|| {
            format!(
                "ask the exec runner `{}` of the {} on which machine its commands run",
                self.name,
                self.caller.who()
            )
        })
    }

    /// The engine calls it on a thread of its own, so it may block.
    fn shutdown(&self) {
        // This method may be called again, but the plugin's op may be called only once.
        if self.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        let ended = within(SHUTDOWN_LIMIT, self.handle.shutdown(Default::default()));
        let why = match ended {
            Some(Ok(_)) => return,
            Some(Err(why)) => format!("{why:#}"),
            None => format!("it did not end in {} s", SHUTDOWN_LIMIT.as_secs()),
        };
        // The processes that it started and that are left are killed when the connection closes.
        tracing::debug!(
            plugin = &*self.caller.plugin,
            runner = %self.name,
            error = %why,
            "an exec runner did not shut down cleanly"
        );
    }
}

#[async_trait::async_trait]
impl HostRoute for RemoteRunner {
    async fn route_to_client(&self, ctx: &RunnerCtx<'_>, endpoint: &ClientEndpoint) -> ClientRoute {
        self.route(ctx, endpoint).await.unwrap_or_else(|why| {
            ClientRoute::unreachable(format!(
                "the exec runner `{}` could not say how its target reaches this host: {why:#}",
                self.name
            ))
        })
    }
}

/// Waits for `future` on this thread, for at most `limit`. The thread may belong to no runtime.
fn within<F: Future>(limit: Duration, future: F) -> Option<F::Output> {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    let begun = Instant::now();
    loop {
        if let Poll::Ready(done) = future.as_mut().poll(&mut cx) {
            return Some(done);
        }
        std::thread::park_timeout(limit.checked_sub(begun.elapsed())?);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_waits_for_an_answer_and_no_longer_than_it_may() {
        let (tell, told) = futures::channel::oneshot::channel();
        let teller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            tell.send(7)
        });
        assert_eq!(within(Duration::from_secs(60), told), Some(Ok(7)));
        teller.join().expect("no panic").expect("it was told");

        let since = Instant::now();
        let never = std::future::pending::<()>();
        assert_eq!(within(Duration::from_millis(20), never), None);
        assert!(since.elapsed() >= Duration::from_millis(20));
    }
}
