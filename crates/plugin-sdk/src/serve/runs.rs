//! The runs that may start their command in an exec runner, which heph has.
//!
//! An author's driver names its runner by address, with
//! [`RunnerRef::target`](hexecrunner::RunnerRef::target). `hexecrunner` asks the host that has the run,
//! which here is [`Runs`], and that asks heph through the run itself.

use anyhow::Context as _;
use futures::future::{Either, select};
use hcore::hasync::Cancellable;
use hexecrunner::{PathPolicy, PrepareOutcome, RunnerHost, SpecRewrite};
use hplugin::driver::TargetAddr;
use hplugin::driver::targetdef::{InputOrigin, TargetDef};
use plugin_abi::convert1::runner as convert;
use plugin_abi::link;
use plugin_abi::protocol::ops::run;
use plugin_abi::session::cancel::Reason;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Once, PoisonError};

/// Those of this library that go on now, by
/// [`RunRequest::run_id`](hplugin::driver::RunRequest::run_id).
static LIVE: LazyLock<Mutex<HashMap<String, Arc<Live>>>> = LazyLock::new(Default::default);

struct Live {
    ours: Arc<run::Handle>,
    /// `origin_id` and ref of each input that stands for a runner.
    runners: Vec<(String, TargetAddr)>,
}

fn live() -> MutexGuard<'static, HashMap<String, Arc<Live>>> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// At the start of a plugin, so that a driver that asks for a runner in a run without one hears that,
/// and not that this library can't have any.
pub(super) fn install() {
    // `hexecrunner` keeps every host that it gets.
    static ONCE: Once = Once::new();
    ONCE.call_once(|| hexecrunner::install_host(Arc::new(Runs)));
}

/// Whether the run is one that heph asked for over this interface. A library can be loaded over both.
pub(crate) fn has(run_id: &str) -> bool {
    live().contains_key(run_id)
}

/// A run that can ask, until this is dropped.
pub(super) struct CanAsk(String);

impl CanAsk {
    /// The run is `id`'s, and gets one if it has none.
    ///
    /// Also where `target` has no runner: heph then refuses what the driver asks for, in its own words,
    /// and knows that the run may not pass. This library's words would stay as they were built.
    pub(super) fn of(id: &mut String, target: &TargetDef, ours: &Arc<run::Handle>) -> Self {
        static UNNAMED: AtomicU64 = AtomicU64::new(0);

        let inputs = target.inputs.iter();
        let runners = inputs.filter(|input| input.origin == InputOrigin::Runner);
        let runners: Vec<_> = runners
            .map(|input| (input.origin_id.clone(), input.r#ref.clone()))
            .collect();
        // Where heph's hosts are in the same list as [`Runs`], the run has heph's id for them and this
        // one for us: heph would ask the plugin what the plugin asks heph.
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
    /// Of a runner that the target does not declare, the address. No input has that for an id, so heph
    /// refuses it and says which there are, and knows then that the run may not pass.
    fn origin_of(&self, runner: &TargetAddr) -> String {
        let declared = self.runners.iter().find(|(_, has)| has == runner);
        declared.map_or_else(|| runner.to_string(), |(id, _)| id.clone())
    }
}

/// Stands for heph's host.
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
            // heph has made of it what it had to.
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
            // heph hears of it, and the runner may end what it was starting.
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
