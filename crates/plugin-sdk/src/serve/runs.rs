//! The runs that may start their command in an exec runner. The runners are in heph.
//!
//! An author's driver names its runner by address, with
//! [`RunnerRef::target`](hexecrunner::RunnerRef::target). `hexecrunner` asks the host that owns the
//! run. In a plugin that host is [`Runs`], which asks heph through the handle of the run.

use anyhow::Context as _;
use futures::future::{Either, select};
use hcore::hasync::Cancellable;
use hexecrunner::{PathPolicy, PrepareOutcome, RunnerHost, SpecRewrite};
use hplugin::driver::TargetAddr;
use hplugin::driver::targetdef::{InputOrigin, TargetDef};
use plugin_abi::convert::runner as convert;
use plugin_abi::link;
use plugin_abi::protocol::ops::run;
use plugin_abi::session::cancel::Reason;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Once, PoisonError};

/// The current runs of this library, by
/// [`RunRequest::run_id`](hplugin::driver::RunRequest::run_id).
static LIVE: LazyLock<Mutex<HashMap<String, Arc<Live>>>> = LazyLock::new(Default::default);

struct Live {
    ours: Arc<run::Handle>,
    /// The `origin_id` and the address of each input that stands for a runner.
    runners: Vec<(String, TargetAddr)>,
}

fn live() -> MutexGuard<'static, HashMap<String, Arc<Live>>> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Registers [`Runs`] when a plugin starts. If a driver then asks for a runner in a run that has none,
/// the error says that, and not that this library cannot use runners.
pub(super) fn install() {
    // `hexecrunner` keeps every host that it gets, so register only once.
    static ONCE: Once = Once::new();
    ONCE.call_once(|| hexecrunner::install_host(Arc::new(Runs)));
}

/// The run with this id can ask heph for runners until this is dropped.
pub(super) struct CanAsk(String);

impl CanAsk {
    /// Registers the run under `id`. An empty `id` is replaced by a new one.
    ///
    /// A run whose `target` has no runner is registered too. If its driver asks for a runner, heph
    /// refuses the request and knows that the run must not succeed. The error text then comes from the
    /// current heph, and not from the version of the SDK that this library was built with.
    pub(super) fn of(id: &mut String, target: &TargetDef, ours: &Arc<run::Handle>) -> Self {
        static UNNAMED: AtomicU64 = AtomicU64::new(0);

        let inputs = target.inputs.iter();
        let runners = inputs.filter(|input| input.origin == InputOrigin::Runner);
        let runners: Vec<_> = runners
            .map(|input| (input.origin_id.clone(), input.r#ref.clone()))
            .collect();
        // With one copy, heph's hosts and [`Runs`] are in the same list. The run then needs an id here
        // that differs from heph's id. With the same id, heph would ask the plugin what the plugin asks
        // heph.
        if id.is_empty() || link::one_copy() {
            *id = format!("unnamed-{}", UNNAMED.fetch_add(1, Ordering::Relaxed));
        }
        let ours = ours.clone();
        live().insert(id.clone(), Arc::new(Live { ours, runners }));
        Self(id.clone())
    }
}

impl Drop for CanAsk {
    fn drop(&mut self) {
        live().remove(&self.0);
    }
}

impl Live {
    /// The `origin_id` of the input for `runner`. For a runner that the target does not declare, this
    /// is the address. No input has an address as its id, so heph refuses it and lists the runners that
    /// there are. heph then also knows that the run must not succeed.
    fn origin_of(&self, runner: &TargetAddr) -> String {
        let declared = self.runners.iter().find(|(_, has)| has == runner);
        declared.map_or_else(|| runner.to_string(), |(id, _)| id.clone())
    }
}

/// Stands in for heph's own runner host.
struct Runs;

#[async_trait::async_trait]
impl RunnerHost for Runs {
    fn owns(&self, run_id: &str) -> bool {
        live().contains_key(run_id)
    }

    fn alive(&self) -> bool {
        true
    }

    async fn prepare(
        &self,
        run_id: &str,
        addr: &TargetAddr,
        command: SpecRewrite,
        tty: bool,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<PrepareOutcome> {
        let none = PathPolicy::default();
        let command = self.prepare_command(run_id, addr, command, &none, tty, ctoken);
        Ok(PrepareOutcome {
            rewrite: command.await?,
            // heph has already prepared the command, so no fallback `PATH` may be added here.
            supplies_environment: true,
        })
    }

    async fn prepare_command(
        &self,
        run_id: &str,
        addr: &TargetAddr,
        command: SpecRewrite,
        path: &PathPolicy,
        tty: bool,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<SpecRewrite> {
        let run = live().get(run_id).cloned();
        let run = run.with_context(|| format!("exec runner {addr}: the run is over"))?;
        let request = convert::PrepareExec::new(run.origin_of(addr), command, path, tty);
        let request = convert::prepare_exec_to_pb(request)?;
        let mut pending = run.ours.prepare_exec(request);
        let answer = match select(&mut pending, ctoken.cancelled()).await {
            Either::Left((answer, _)) => answer,
            // Cancel the call in heph and wait for its answer, so that the runner can end what it was
            // starting.
            Either::Right(_) => {
                pending.cancel(match ctoken.timed_out() {
                    true => Reason::Timeout,
                    false => Reason::Request,
                });
                pending.await
            }
        };
        convert::prepare_exec_reply_from_pb(answer?)
    }
}
