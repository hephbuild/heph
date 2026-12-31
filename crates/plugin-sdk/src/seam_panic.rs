//! A panic in plugin code during a call from the host: which component the error
//! names, and where the panic's text goes.
//!
//! The SDK catches every panic of a call that the host makes into the plugin,
//! and returns it as that call's error ([`SeamLabel::panicked`]). The error
//! holds the panic's message. std's panic hook would print the message a second
//! time, unformatted, on stderr, before heph shows the error. So a panic inside
//! a [`guarded`] call goes to `tracing` at `debug`, with its location. A panic
//! outside such a call goes to the previous hook. The function that builds the
//! plugin is guarded too ([`catch`]).

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Once};
use std::task::{Context, Poll};

/// The names of a plugin component in the error of a call to it.
#[derive(Debug, Clone)]
pub(crate) struct SeamLabel {
    /// The plugin's name, from its manifest. `None` for a component wrapped
    /// without one (an in-process test).
    plugin: Option<Arc<str>>,
    /// The word for the component's kind: `driver`, `provider`, `cache backend`.
    kind: &'static str,
    /// The component's name in the engine: `<plugin>.<local>`, `<plugin>`
    /// for one with no local name, or the local name alone with no plugin.
    component: Arc<str>,
}

impl SeamLabel {
    /// A component of `plugin`. `local` is the component's local name, empty if
    /// it has none.
    pub(crate) fn new(plugin: Option<&str>, kind: &'static str, local: &str) -> Self {
        let component: Arc<str> = match (plugin, local) {
            (Some(p), "") => p.into(),
            (Some(p), l) => format!("{p}.{l}").into(),
            (None, "") => "<unnamed>".into(),
            (None, l) => l.into(),
        };
        Self {
            plugin: plugin.map(Into::into),
            kind,
            component,
        }
    }

    /// The component's name in the engine.
    pub(crate) fn component(&self) -> &str {
        &self.component
    }

    /// The error for a panic in `method`. `key` names what the method was called
    /// on, and is empty for nothing. The error also says how to see where the
    /// panic was. It is one line:
    /// "plugin `fault` panicked in driver `fault.drv` during run(//f:l3): boom
    /// (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)".
    pub(crate) fn panicked(&self, method: &str, key: &str, msg: &str) -> String {
        located(self.failed("panicked", method, key, msg))
    }

    /// As [`panicked`](Self::panicked), for a component of `kind` that panicked
    /// in the `method` that returns its name. Its name is not known, so it has
    /// no label.
    pub(crate) fn panicked_unnamed(plugin: &str, kind: &str, method: &str, msg: &str) -> String {
        located(format!(
            "plugin `{plugin}` panicked in a {kind} during {method}: {msg}"
        ))
    }

    /// The error of `method` when the plugin cannot send its answer, because of
    /// `why`.
    pub(crate) fn unsent(&self, method: &str, why: &anyhow::Error) -> String {
        self.failed("failed", method, "", &format!("{why:#}"))
    }

    /// The error of a call that the plugin's runtime dropped before it answered.
    pub(crate) fn aborted(&self, method: &str, key: &str) -> String {
        self.failed("aborted", method, key, "plugin runtime shut down")
    }

    fn failed(&self, what: &str, method: &str, key: &str, msg: &str) -> String {
        let call = if key.is_empty() {
            method.to_owned()
        } else {
            format!("{method}({key})")
        };
        match &self.plugin {
            Some(p) => format!(
                "plugin `{p}` {what} in {} `{}` during {call}: {msg}",
                self.kind, self.component
            ),
            None => format!(
                "{} `{}` {what} during {call}: {msg}",
                self.kind, self.component
            ),
        }
    }
}

/// Adds to a panic's error how to see where the panic was.
fn located(panicked: String) -> String {
    format!("{panicked} (HEPH_LOG={LOCATION_FILTER} logs where it panicked)")
}

thread_local! {
    /// Whether this thread is inside a [`guarded`] call or a [`catch`], whose
    /// panic becomes an error.
    static GUARDED: Cell<bool> = const { Cell::new(false) };
}

/// Restores [`GUARDED`] on drop, also during an unwind.
struct Restore(bool);

impl Drop for Restore {
    fn drop(&mut self) {
        GUARDED.with(|g| g.set(self.0));
    }
}

fn enter() -> Restore {
    install_hook();
    Restore(GUARDED.with(|g| g.replace(true)))
}

/// The `HEPH_LOG` filter that a panic's error names, which shows the panic's
/// location. [`install_hook`] logs the location at `debug` under this module's
/// target, because the target of a `debug!` here is `module_path!()`. `info`
/// keeps heph's default level for everything else.
const LOCATION_FILTER: &str = concat!("info,", module_path!(), "=debug");

/// Installs a panic hook in front of the current one. It logs a guarded panic
/// at `debug`, and passes any other to the hook that it replaced. It runs once
/// per std instance, and a cdylib has its own std.
fn install_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if GUARDED.with(Cell::get) {
                let location = info
                    .location()
                    .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                    .unwrap_or_default();
                tracing::debug!(
                    %location,
                    panic = %panic_text(info.payload()),
                    "plugin code panicked at the seam; the call returns it as its error"
                );
            } else {
                previous(info);
            }
        }));
    });
}

/// The message of a panic, or a placeholder if its payload is not a string.
pub(crate) fn panic_text(panic: &(dyn std::any::Any + Send)) -> &str {
    if let Some(text) = panic.downcast_ref::<&'static str>() {
        text
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text
    } else {
        "<non-string panic payload>"
    }
}

/// Calls `f`. A panic is caught, and its message is the error.
pub(crate) fn catch<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    let _restore = enter();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .map_err(|p| panic_text(p.as_ref()).to_owned())
}

/// Marks each poll of `fut` as guarded. The caller must still catch the panic:
/// this only decides where the panic hook sends its output.
pub(crate) fn guarded<F: Future>(fut: F) -> Guarded<F> {
    Guarded { fut }
}

pin_project_lite::pin_project! {
    /// [`guarded`]'s future.
    pub(crate) struct Guarded<F> {
        #[pin]
        fut: F,
    }
}

impl<F: Future> Future for Guarded<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let _restore = enter();
        self.project().fut.poll(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_driver_is_named_by_its_plugin() {
        const HINT: &str = " (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)";
        let l = SeamLabel::new(Some("fault"), "driver", "drv");
        assert_eq!(
            l.panicked("run", "//f:l3", "boom"),
            format!("plugin `fault` panicked in driver `fault.drv` during run(//f:l3): boom{HINT}")
        );
        let l = SeamLabel::new(Some("go"), "provider", "");
        assert_eq!(
            l.panicked("get", "//p:t", "x"),
            format!("plugin `go` panicked in provider `go` during get(//p:t): x{HINT}")
        );
        let l = SeamLabel::new(None, "driver", "drv");
        assert_eq!(
            l.panicked("config", "", "x"),
            format!("driver `drv` panicked during config: x{HINT}")
        );
        assert_eq!(
            l.aborted("run", "//f:l3"),
            "driver `drv` aborted during run(//f:l3): plugin runtime shut down",
            "an abort has no panic location to point at"
        );
    }

    /// The filter that the error names shows the location: the hook's event
    /// passes a subscriber with exactly that filter.
    #[test]
    fn the_named_filter_logs_the_panic_location() {
        use tracing_subscriber::layer::SubscriberExt as _;

        #[derive(Clone, Default)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let filter: tracing_subscriber::filter::Targets =
            LOCATION_FILTER.parse().expect("the named filter parses");
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish()
            .with(filter);
        // With one live dispatcher, `tracing` caches the callsite's interest
        // from the current thread, which can be another test's thread without a
        // subscriber. With a second one, it asks all dispatchers.
        let _second = hcore::blocking::set_default(&tracing_subscriber::registry().into());
        hcore::blocking::with_default(&subscriber.into(), || {
            catch::<()>(|| panic!("located")).expect_err("it panics");
        });
        let text = String::from_utf8_lossy(&buf.0.lock().expect("log buffer")).into_owned();
        assert!(
            text.contains("plugin code panicked at the seam") && text.contains("seam_panic.rs:"),
            "the location is logged under the named filter: {text:?}"
        );
    }

    #[test]
    fn catch_returns_the_payload_and_restores_the_flag() {
        let msg =
            catch::<()>(|| std::panic::panic_any(format!("boom {}", 1))).expect_err("it panics");
        assert_eq!(msg, "boom 1");
        assert!(
            !GUARDED.with(Cell::get),
            "the flag is restored after an unwind"
        );
        assert_eq!(catch(|| 3), Ok(3));
    }
}
