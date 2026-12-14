//! A driver for tests that fails on demand, run by run.
//!
//! The engine-retry tests need a run that fails retryably *n* times and then
//! passes, that reports a plain or a still-running failure, that hangs until
//! its timeout stops it or ignores that stop, and that a test can hold at its
//! start to look at what the engine holds meanwhile. Each of those is a
//! [`Fault`] in a [`DriverFaults`] plan, rather than another hand-rolled
//! driver per test file.
//!
//! [`FaultDriver`] wraps exec's managed `bash` driver, so a run gets a real
//! sandbox, its inputs and scratch mounts, and a real `bash` behind every
//! fault that runs the target. Built for the engine's own tests, and for the
//! in-process e2e suite through the `test-support` feature. Never compiled
//! into a release binary.

use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse,
};
use hplugin::error::RetryableKind;
use hplugin::provider::RetrySpec;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// What one run of a [`FaultDriver`] does. Runs past the end of a plan pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// Run the target with `bash`, and return what it returns.
    Pass,
    /// Run the target with `bash`, then fail marked
    /// [`Retryable`](hplugin::error::Retryable) of this kind: `bash`'s own
    /// error when it failed, a fresh one when it passed.
    Retryable(RetryableKind),
    /// Run the target with `bash`, then fail with no mark.
    Plain,
    /// Run the target with `bash`, then fail marked
    /// [`StillRunning`](hplugin::error::StillRunning): it would have been
    /// retryable, but the run could not be confirmed over.
    StillRunning,
    /// Wait until the run's token is cancelled, then return cancelled: what a
    /// timeout stops within its grace.
    Hang,
    /// Never return, whatever the token says: what a timeout abandons after
    /// its grace.
    Deaf,
}

impl Fault {
    /// Whether this run fails, and so leaves [`DriverFaults::leave_file`].
    fn fails(&self) -> bool {
        !matches!(self, Self::Pass)
    }
}

/// How a [`FaultDriver`] misbehaves, and what a test reads of its runs.
/// Shared: the test keeps one handle, the driver another.
#[derive(Debug)]
pub struct DriverFaults {
    name: String,
    plan: Vec<Fault>,
    retry_default: Option<Arc<RetrySpec>>,
    leave_file: Option<String>,
    gated: Vec<usize>,
    gate: tokio::sync::Semaphore,
    started: tokio::sync::watch::Sender<usize>,
    runs: AtomicUsize,
    shell_runs: AtomicUsize,
    leftovers: parking_lot::Mutex<Vec<bool>>,
    rendered: parking_lot::Mutex<Vec<std::collections::BTreeMap<String, String>>>,
    parses: AtomicUsize,
    parses_seeing_retry: AtomicUsize,
}

impl Default for DriverFaults {
    fn default() -> Self {
        Self {
            name: "fault".to_string(),
            plan: Vec::new(),
            retry_default: None,
            leave_file: None,
            gated: Vec::new(),
            gate: tokio::sync::Semaphore::new(0),
            started: tokio::sync::watch::Sender::new(0),
            runs: AtomicUsize::new(0),
            shell_runs: AtomicUsize::new(0),
            leftovers: parking_lot::Mutex::new(Vec::new()),
            rendered: parking_lot::Mutex::new(Vec::new()),
            parses: AtomicUsize::new(0),
            parses_seeing_retry: AtomicUsize::new(0),
        }
    }
}

impl DriverFaults {
    /// A driver named `fault` that passes every run.
    pub fn new() -> Self {
        Self::default()
    }

    /// The driver's registered name, what a BUILD file's `driver =` says.
    #[must_use]
    pub fn named(mut self, name: &str) -> Self {
        self.name = name.to_string();
        self
    }

    /// What each run does, in order; runs past the end pass.
    #[must_use]
    pub fn plan(mut self, plan: impl IntoIterator<Item = Fault>) -> Self {
        self.plan = plan.into_iter().collect();
        self
    }

    /// The retry policy the driver advertises from `parse`
    /// (`TargetDef.retry`): what applies when the target says nothing.
    #[must_use]
    pub fn retry_default(mut self, spec: RetrySpec) -> Self {
        self.retry_default = Some(Arc::new(spec));
        self
    }

    /// Each failing run first writes this file at its sandbox's root, and
    /// each run first records whether it was there ([`leftovers`](Self::leftovers)):
    /// what a test reads to see whether an attempt's sandbox was clean.
    #[must_use]
    pub fn leave_file(mut self, name: &str) -> Self {
        self.leave_file = Some(name.to_string());
        self
    }

    /// The runs (counted from 1) that wait at their start, once counted and
    /// signalled, until [`open`](Self::open) lets one through or their token
    /// is cancelled.
    #[must_use]
    pub fn gate(mut self, runs: impl IntoIterator<Item = usize>) -> Self {
        self.gated = runs.into_iter().collect();
        self
    }

    /// Let `n` more gated runs through.
    pub fn open(&self, n: usize) {
        self.gate.add_permits(n);
    }

    /// Calls of `run`, so far.
    pub fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    /// Calls of `run_shell`, so far.
    pub fn shell_runs(&self) -> usize {
        self.shell_runs.load(Ordering::SeqCst)
    }

    /// Calls of `parse`, so far.
    pub fn parses(&self) -> usize {
        self.parses.load(Ordering::SeqCst)
    }

    /// Calls of `parse` whose spec carried the target's `retry`: none, when
    /// the engine keeps it from drivers (engine-retry I1).
    pub fn parses_seeing_retry(&self) -> usize {
        self.parses_seeing_retry.load(Ordering::SeqCst)
    }

    /// For each run, in order, whether it found the
    /// [`leave_file`](Self::leave_file) already in its sandbox.
    pub fn leftovers(&self) -> Vec<bool> {
        self.leftovers.lock().clone()
    }

    /// For each run, in order, the deferred values the host rendered for it
    /// (`RunRequest::deferred`'s ready ones), keyed by the field's raw text:
    /// what a test reads to see what each attempt was handed.
    pub fn rendered(&self) -> Vec<std::collections::BTreeMap<String, String>> {
        self.rendered.lock().clone()
    }

    /// Resolves once `n` runs (of either kind) have started.
    pub async fn started(&self, n: usize) {
        let mut rx = self.started.subscribe();
        // The sender lives as long as `self`: the wait cannot fail.
        drop(rx.wait_for(|started| *started >= n).await);
    }
}

/// Exec's managed `bash`, misbehaving as its [`DriverFaults`] say.
pub struct FaultDriver {
    inner: hplugin_exec::pluginexec::Driver,
    faults: Arc<DriverFaults>,
}

impl FaultDriver {
    pub fn new(faults: Arc<DriverFaults>) -> Self {
        Self {
            inner: hplugin_exec::pluginexec::Driver::new_bash().with_host_path(),
            faults,
        }
    }

    /// Count the run, record its sandbox's leftover, signal its start and
    /// wait at the gate if it is gated. Returns its fault.
    async fn begin(
        &self,
        counter: &AtomicUsize,
        req: &ManagedRunRequest<'_, '_>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<Fault> {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        let fault = self.faults.plan.get(n).cloned().unwrap_or(Fault::Pass);
        self.faults.rendered.lock().push(
            req.request
                .deferred
                .iter()
                .filter_map(|(k, v)| match v {
                    hplugin::driver::DeferredValue::Ready(s) => Some((k.clone(), s.clone())),
                    _ => None,
                })
                .collect(),
        );
        if let Some(name) = &self.faults.leave_file {
            let path = req.sandbox_dir.join(name);
            self.faults.leftovers.lock().push(path.exists());
            if fault.fails() {
                std::fs::write(&path, b"left by a failed attempt")
                    .with_context(|| format!("leaving {}", path.display()))?;
            }
        }
        self.faults.started.send_modify(|s| *s += 1);
        if self.faults.gated.contains(&(n + 1)) {
            tokio::select! {
                permit = self.faults.gate.acquire() => permit?.forget(),
                () = ctoken.cancelled() => {
                    return Err(anyhow::Error::new(hplugin::error::CancelledError));
                }
            }
        }
        Ok(fault)
    }

    async fn bash(
        &self,
        req: ManagedRunRequest<'_, '_>,
        ctoken: &(dyn Cancellable + Send + Sync),
        shell: bool,
    ) -> anyhow::Result<ManagedRunResponse> {
        if shell {
            ManagedDriver::run_shell(&self.inner, req, ctoken).await
        } else {
            ManagedDriver::run(&self.inner, req, ctoken).await
        }
    }

    async fn run_as(
        &self,
        fault: Fault,
        req: ManagedRunRequest<'_, '_>,
        ctoken: &(dyn Cancellable + Send + Sync),
        shell: bool,
    ) -> anyhow::Result<ManagedRunResponse> {
        let failed = |res: anyhow::Result<ManagedRunResponse>, what: &str| match res {
            Ok(_) => anyhow::anyhow!("{what}, injected by the fault driver"),
            Err(e) => e,
        };
        match fault {
            Fault::Pass => self.bash(req, ctoken, shell).await,
            Fault::Retryable(kind) => {
                let e = failed(self.bash(req, ctoken, shell).await, "a retryable failure");
                Err(hplugin::error::Retryable::new(kind, "injected").mark(e))
            }
            Fault::Plain => Err(failed(
                self.bash(req, ctoken, shell).await,
                "a plain failure",
            )),
            Fault::StillRunning => {
                let e = failed(
                    self.bash(req, ctoken, shell).await,
                    "a still-running failure",
                );
                Err(hplugin::error::StillRunning::new("injected").mark(e))
            }
            Fault::Hang => {
                ctoken.cancelled().await;
                Err(anyhow::Error::new(hplugin::error::CancelledError))
            }
            Fault::Deaf => std::future::pending().await,
        }
    }
}

#[async_trait::async_trait]
impl ManagedDriver for FaultDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: self.faults.name.clone(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        ManagedDriver::schema(&self.inner)
    }

    async fn parse(
        &self,
        req: ParseRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        self.faults.parses.fetch_add(1, Ordering::SeqCst);
        if req.target_spec.retry.is_some() {
            self.faults
                .parses_seeing_retry
                .fetch_add(1, Ordering::SeqCst);
        }
        let mut res = ManagedDriver::parse(&self.inner, req, ctoken).await?;
        if let Some(spec) = &self.faults.retry_default {
            res.target_def.retry = Some(Arc::clone(spec));
        }
        Ok(res)
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.inner, req, ctoken).await
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let fault = self.begin(&self.faults.runs, &req, ctoken).await?;
        self.run_as(fault, req, ctoken, false).await
    }

    fn supports_shell(&self) -> bool {
        true
    }

    async fn run_shell<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let fault = self.begin(&self.faults.shell_runs, &req, ctoken).await?;
        self.run_as(fault, req, ctoken, true).await
    }

    // Not `bash`'s: a fault that never reaches `bash` never arms the clock,
    // and a timeout must still stop it. The whole run is timed.
}
