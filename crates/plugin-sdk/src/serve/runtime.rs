//! The threads that the plugin's code runs on. They belong to the plugin. The code never runs on the
//! thread that heph calls from.
//!
//! A plugin's library has its own copy of tokio, which does not work on a thread of heph. heph also
//! needs that thread for other work.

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

/// The runtime of the library. All its connections share it.
static RUNTIME: OnceLock<std::io::Result<Runtime>> = OnceLock::new();

/// The threads that a component runs on.
#[derive(Clone, Copy)]
struct Threads {
    /// Returns the runtime, and starts it at the first call.
    on: fn() -> anyhow::Result<&'static Handle>,
    /// Returns the runtime if it has started, and does not start it.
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
        // The same size as heph's own runtime, because a plugin may block one worker for each process
        // that it waits for.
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

/// Work on the runtime. Dropping this aborts the work.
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

/// What every call to one component of the plugin needs to know about it.
#[derive(Clone)]
pub(super) struct Component {
    pub(super) plugin: Arc<str>,
    label: Arc<SeamLabel>,
    connection: Arc<Connection>,
    threads: Threads,
}

impl Component {
    /// `kind` is the word that the message of a panic uses, such as "provider".
    pub(super) fn new(
        plugin: &str,
        kind: &'static str,
        name: &str,
        connection: &Arc<Connection>,
    ) -> Self {
        // A component that has the plugin's own name is reached by the name of the plugin alone.
        let local = if name == plugin { "" } else { name };
        Self {
            plugin: plugin.into(),
            label: Arc::new(SeamLabel::new(Some(plugin), kind, local)),
            connection: connection.clone(),
            threads: OWN,
        }
    }

    /// Makes the component run on the threads that only cache backends use.
    pub(super) fn of_backends(mut self) -> Self {
        self.threads = BACKENDS;
        self
    }

    /// Gets a declaration of the component that heph cannot do without. A panic becomes an error that
    /// names the component, and the plugin does not start.
    pub(super) fn declares<T>(&self, declaration: impl FnOnce() -> T) -> anyhow::Result<T> {
        let failed = |panic: String| self.label.panicked("declaration", "", &panic);
        seam_panic::catch(declaration).map_err(|panic| anyhow::Error::msg(failed(panic)))
    }

    /// Calls the component's `method` for `key`. A panic becomes an error that names the component, the
    /// method and the key.
    pub(super) fn calls<T>(
        &self,
        method: &str,
        key: &str,
        call: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let failed = |panic: String| self.label.panicked(method, key, &panic);
        seam_panic::catch(call).map_err(|panic| anyhow::Error::msg(failed(panic)))?
    }

    /// Gets an answer of the component's `method` that heph can do without. After a panic the result is
    /// `None`, and heph's log gets an error that names the component and the method.
    pub(super) fn says<T>(&self, method: &str, answer: impl FnOnce() -> T) -> Option<T> {
        let answer = seam_panic::catch(answer);
        let answer = answer.map_err(|panic| self.label.panicked(method, "", &panic));
        self.or_logged(answer)
    }

    /// Like [`says`](Self::says), for an `answer` of `method` that is already converted to a message.
    /// It is an error if no message can hold the answer.
    pub(super) fn sends<T>(&self, method: &str, answer: anyhow::Result<T>) -> Option<T> {
        self.or_logged(answer.map_err(|why| self.label.unsent(method, &why)))
    }

    fn or_logged<T>(&self, answer: Result<T, String>) -> Option<T> {
        let (plugin, component) = (&*self.plugin, self.label.component());
        answer
            .inspect_err(|why| tracing::error!(plugin, component, "{why}"))
            .ok()
    }

    /// Drops `held`, a value of the author's code, on this thread. Nothing in heph may wait for this
    /// thread. A panic becomes a line in heph's log, which calls the drop `op`. The drop runs inside
    /// the component's runtime if that has started. The drop does not start it.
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

/// Starts `body` at once. It does the work of one call from heph: `op` on `key`, at the component `of`.
/// A panic becomes an error that names all three. The log lines and the processes of `body` go to the
/// connection that heph called over.
///
/// Dropping the returned future ends `body` at its next await.
pub(super) fn spawn<T: Send + 'static>(
    of: &Component,
    op: &'static str,
    key: impl Display + Send,
    body: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> impl Future<Output = anyhow::Result<T>> + Send {
    let body = connection::working_for(of.connection.clone(), seam_panic::guarded(body));
    spawn_on((of.threads.on)(), of.label.clone(), op, key, body)
}

/// Like [`spawn`], on the runtime `on`. If `on` is an error, the call fails with it.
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

/// Runs `f`, which may wait, for `connection` on a new thread. It does not use [`runtime`], so a plugin
/// that has only cache backends never starts that runtime. `f` runs to its end, even if the returned
/// future is dropped.
pub(super) fn blocking<T: Send + 'static>(
    connection: Arc<Connection>,
    f: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = anyhow::Result<T>> + Send {
    let (done, waits) = tokio::sync::oneshot::channel();
    let f = move || {
        // `send` fails if the returned future was dropped. The result is then not needed.
        drop(done.send(connection::run_for(connection, f)));
    };
    let named = std::thread::Builder::new().name("heph-plugin-waits".to_owned());
    let started = named.spawn(f);
    async move {
        started.context("starting a thread of the plugin's")?;
        waits.await.context("a thread of the plugin's has ended")
    }
}

/// Like [`blocking`], for one call from heph: `op` on `key`, at the component `of`.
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

    /// If the machine cannot start more threads, only the call fails. A panic here would reach the
    /// boundary between the plugin and heph. heph's side adds to the error whose call it was.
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
