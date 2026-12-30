//! Where the plugin's code runs: threads of its own, and never the one that heph calls from.
//!
//! The tokio in a plugin's library is not heph's, so on a thread of heph's nothing of it works. That
//! thread also belongs to heph, which has other work for it.

use super::connection::{self, Connection};
use crate::backend_runtime::{backend_runtime, backend_runtime_if_built};
use crate::seam_panic::{self, SeamLabel, panic_text};
use anyhow::Context as _;
use std::fmt::Display;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::{JoinError, JoinHandle};

/// The library's one runtime, whatever the number of its connections.
static RUNTIME: OnceLock<std::io::Result<Runtime>> = OnceLock::new();

/// The threads that a component runs on.
#[derive(Clone, Copy)]
struct Threads {
    /// They are there from the first call on.
    on: fn() -> anyhow::Result<&'static Handle>,
    /// Those that are there already.
    there: fn() -> Option<&'static Handle>,
}

const OWN: Threads = Threads {
    on: runtime,
    there: || Some(RUNTIME.get()?.as_ref().ok()?.handle()),
};

const BACKENDS: Threads = Threads {
    on: || Ok(backend_runtime()?.handle()),
    there: || Some(backend_runtime_if_built()?.handle()),
};

fn runtime() -> anyhow::Result<&'static Handle> {
    let runtime = RUNTIME.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(8, usize::from);
        tracing::debug!(workers = cpus, "the plugin's runtime starts");
        // As large as heph's own: a plugin may park a worker for each process it waits for.
        Builder::new_multi_thread()
            .worker_threads(cpus)
            .max_blocking_threads(8 * cpus + 64)
            .thread_name("heph-plugin-worker")
            .enable_all()
            .build()
    });
    match runtime {
        Ok(runtime) => Ok(runtime.handle()),
        Err(why) => Err(anyhow::anyhow!("starting the plugin's threads: {why}")),
    }
}

/// Work on the runtime. It ends with this: whoever drops it has no more use for it.
struct Task<T>(JoinHandle<T>);

impl<T> Future for Task<T> {
    type Output = Result<T, JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A component of the plugin's, as every call to it needs it.
#[derive(Clone)]
pub(super) struct Component {
    pub(super) plugin: Arc<str>,
    label: Arc<SeamLabel>,
    connection: Arc<Connection>,
    threads: Threads,
}

impl Component {
    /// `kind` as in a panic's message: "provider".
    pub(super) fn new(
        plugin: &str,
        kind: &'static str,
        name: &str,
        connection: &Arc<Connection>,
    ) -> Self {
        // A component that has the plugin's own name is reached as the plugin.
        let local = if name == plugin { "" } else { name };
        Self {
            plugin: plugin.into(),
            label: Arc::new(SeamLabel::new(Some(plugin), kind, local)),
            connection: connection.clone(),
            threads: OWN,
        }
    }

    /// Runs on the cache backends' own threads.
    pub(super) fn of_backends(mut self) -> Self {
        self.threads = BACKENDS;
        self
    }

    /// What the component says of itself, without which heph can't use it. A panic of it is an error that
    /// names the component, and the plugin does not start.
    pub(super) fn declares<T>(&self, declaration: impl FnOnce() -> T) -> anyhow::Result<T> {
        let failed = |panic: String| self.label.panicked("declaration", "", &panic);
        seam_panic::catch(declaration).map_err(|panic| anyhow::Error::msg(failed(panic)))
    }

    /// What the component's `method` answers for `key`. A panic of it is an error that names all three.
    pub(super) fn calls<T>(
        &self,
        method: &str,
        key: &str,
        call: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let failed = |panic: String| self.label.panicked(method, key, &panic);
        seam_panic::catch(call).map_err(|panic| anyhow::Error::msg(failed(panic)))?
    }

    /// What the component's `method` says, where heph can do without it. A panic of it is an error in
    /// heph's log that names both, and `None`.
    pub(super) fn says<T>(&self, method: &str, answer: impl FnOnce() -> T) -> Option<T> {
        let answer = seam_panic::catch(answer);
        let answer = answer.map_err(|panic| self.label.panicked(method, "", &panic));
        self.or_logged(answer)
    }

    /// The same for an answer of `method` as heph gets it, which may be that no message can hold it.
    pub(super) fn sends<T>(&self, method: &str, answer: anyhow::Result<T>) -> Option<T> {
        self.or_logged(answer.map_err(|why| self.label.unsent(method, &why)))
    }

    fn or_logged<T>(&self, answer: Result<T, String>) -> Option<T> {
        let (plugin, component) = (&*self.plugin, self.label.component());
        answer
            .inspect_err(|why| tracing::error!(plugin, component, "{why}"))
            .ok()
    }

    /// Drops `held`, which is the author's, on this thread, which nothing of heph's may wait for. A panic
    /// of it is a line in heph's log, and `op` is what the drop is called there. Its runtime is around it
    /// if the component has had a call, and is not started for this.
    pub(super) fn let_go<T>(&self, op: &'static str, held: T) {
        connection::run_for(self.connection.clone(), || {
            let _threads = (self.threads.there)().map(Handle::enter);
            if let Err(panic) = seam_panic::catch(|| drop(held)) {
                tracing::warn!(
                    error = self.label.panicked(op, "", &panic),
                    "a plugin's panic"
                );
            }
        });
    }
}

/// Starts `body` at once, for one call of heph's: `op` on `key`, at the component `of`. A panic of it
/// is an error that names all three. What it logs, and the processes it starts, go to the heph that
/// called.
///
/// Dropping what it returns ends the body at its next await.
pub(super) fn spawn<T: Send + 'static>(
    of: &Component,
    op: &'static str,
    key: impl Display + Send,
    body: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> impl Future<Output = anyhow::Result<T>> + Send {
    let body = connection::working_for(of.connection.clone(), seam_panic::guarded(body));
    spawn_on((of.threads.on)(), of.label.clone(), op, key, body)
}

/// [`spawn`] on the threads that `on` found, or not.
fn spawn_on<T: Send + 'static>(
    on: anyhow::Result<&Handle>,
    label: Arc<SeamLabel>,
    op: &'static str,
    key: impl Display + Send,
    body: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> impl Future<Output = anyhow::Result<T>> + Send {
    let task = on.map(|on| Task(hcore::hmemoizer::spawn_on_with_cycle_ctx(on, body)));
    async move {
        let failed = match task?.await {
            Ok(done) => return done,
            Err(failed) => failed,
        };
        let key = key.to_string();
        Err(anyhow::Error::msg(match failed.try_into_panic() {
            Ok(panic) => label.panicked(op, &key, panic_text(&*panic)),
            Err(_) => label.aborted(op, &key),
        }))
    }
}

/// Runs what may wait, for `connection`, on a thread of its own: a plugin that has nothing but cache
/// backends never starts [`runtime`]'s. It runs to its end, also if this is dropped.
pub(super) fn blocking<T: Send + 'static>(
    connection: Arc<Connection>,
    f: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = anyhow::Result<T>> + Send {
    let (done, waits) = tokio::sync::oneshot::channel();
    let f = move || {
        // Nobody may be left who wants it.
        drop(done.send(connection::run_for(connection, f)));
    };
    let named = std::thread::Builder::new().name("heph-plugin-waits".to_owned());
    let started = named.spawn(f);
    async move {
        started.context("starting a thread of the plugin's")?;
        waits.await.context("a thread of the plugin's has ended")
    }
}

/// [`blocking`] for one call of heph's: `op` on `key`, at the component `of`, which may wait.
pub(super) fn waits<T: Send + 'static>(
    of: &Component,
    op: &'static str,
    key: String,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> impl Future<Output = anyhow::Result<T>> + Send {
    let on = of.clone();
    let done = blocking(of.connection.clone(), move || on.calls(op, &key, f));
    async move { done.await? }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A machine that has no more threads to give costs the call, and not heph: a panic here would be one
    /// at the seam. heph's side says whose call it was.
    #[test]
    fn threads_that_cannot_be_started_are_the_calls_error() {
        let ran = Arc::new(AtomicBool::new(false));
        let body = {
            let ran = ran.clone();
            async move {
                ran.store(true, Ordering::SeqCst);
                Ok(())
            }
        };
        let label = Arc::new(SeamLabel::new(Some("p"), "cache backend", ""));
        let none = Err(anyhow::anyhow!("no thread to spawn").context("build the runtime"));
        let called = spawn_on(none, label, "open", "", body);
        let why = futures::executor::block_on(called).expect_err("no threads");
        assert_eq!(format!("{why:#}"), "build the runtime: no thread to spawn");
        assert!(!ran.load(Ordering::SeqCst), "the author's code never runs");
    }
}
