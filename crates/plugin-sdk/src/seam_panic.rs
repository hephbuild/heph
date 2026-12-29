//! A panic in plugin code at the seam: who it is named after, and where its
//! text goes.
//!
//! The SDK catches every panic of a call the host makes into the plugin and
//! returns it as that call's error ([`SeamLabel::panicked`]). The message is
//! the error's; std's panic hook would print it a second time, raw, on
//! stderr, before the error was even rendered. So a panic inside a
//! [`guarded`] call goes to `tracing` at `debug`, with its location, and only
//! a panic outside one keeps the hook it had. A cdylib's create entry is
//! guarded too, through [`create_entry`](crate::stabby::create_entry).

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Once};
use std::task::{Context, Poll};

/// What a plugin component is called in a seam diagnostic.
#[derive(Debug, Clone)]
pub(crate) struct SeamLabel {
    /// The plugin's name, from its manifest. `None` for a component wrapped
    /// without one (an in-process test).
    plugin: Option<Arc<str>>,
    /// The component's kind: `driver`, `provider` or `function`.
    kind: &'static str,
    /// The component's name in the engine: `<plugin>.<local>`, `<plugin>`
    /// for one with no local name, or the local name alone with no plugin.
    component: Arc<str>,
}

impl SeamLabel {
    /// A component of `plugin`, `local` being the name its own `config()`
    /// reports (empty for none).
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

    /// The plugin's name, when the component was wrapped with one.
    pub(crate) fn plugin(&self) -> Option<&str> {
        self.plugin.as_deref()
    }

    /// [`plugin`](Self::plugin), shared, for a value that outlives the label's
    /// borrow (a call's executor).
    pub(crate) fn plugin_shared(&self) -> Option<Arc<str>> {
        self.plugin.clone()
    }

    /// The component's name in the engine.
    pub(crate) fn component(&self) -> &str {
        &self.component
    }

    /// The error a panic in `method` turns into, `key` naming what it was
    /// called on (empty for nothing), and how to see where it panicked:
    /// "plugin `fault` panicked in driver `fault.drv` during run(//f:l3): boom
    /// (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)",
    /// on one line.
    pub(crate) fn panicked(&self, method: &str, key: &str, msg: &str) -> String {
        located(self.failed("panicked", method, key, msg))
    }

    /// As [`panicked`](Self::panicked), for a component of `kind` that
    /// panicked as it was asked for its name, so that no label can have it.
    pub(crate) fn panicked_unnamed(plugin: &str, kind: &str, msg: &str) -> String {
        located(format!(
            "plugin `{plugin}` panicked in a {kind} during name: {msg}"
        ))
    }

    /// The error of `method`, whose answer the plugin cannot send for `why`.
    pub(crate) fn unsent(&self, method: &str, why: &anyhow::Error) -> String {
        self.failed("failed", method, "", &format!("{why:#}"))
    }

    /// The error a call the plugin's runtime dropped before it answered
    /// turns into.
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

/// A panic's error, and how to see where it was.
fn located(panicked: String) -> String {
    format!("{panicked} (HEPH_LOG={LOCATION_FILTER} logs where it panicked)")
}

thread_local! {
    /// Whether this thread is inside a [`guarded`] call, whose panic is
    /// caught and returned as its error.
    static GUARDED: Cell<bool> = const { Cell::new(false) };
}

/// Restores [`GUARDED`] on drop, an unwind included.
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

/// The `HEPH_LOG` filter a panic's error names, to see the panic's location:
/// [`install_hook`] logs it at `debug` under this module's target (a
/// `debug!` here defaults to `module_path!()`), and `info` keeps heph's
/// default level for everything else.
const LOCATION_FILTER: &str = concat!("info,", module_path!(), "=debug");

/// Chain a hook in front of the one std has: a guarded panic is logged at
/// `debug`, any other goes to the hook it replaced. Once per std instance,
/// which for a cdylib is its own.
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

/// What a panic said, as well as that can be known.
///
/// The host's half of the stabby interface has a copy
/// (`plugin_stabby::seam::panic_text`), which goes away with it.
pub(crate) fn panic_text(panic: &(dyn std::any::Any + Send)) -> &str {
    if let Some(text) = panic.downcast_ref::<&'static str>() {
        text
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text
    } else {
        "<non-string panic payload>"
    }
}

/// `f`, with a panic caught and returned as its text.
pub(crate) fn catch<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    let _restore = enter();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .map_err(|p| panic_text(p.as_ref()).to_owned())
}

/// `fut`, each poll inside a guarded call. The caller still catches the
/// panic: this only routes its hook output.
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

    /// The filter the error names does show the location: the hook's event
    /// passes it, under a subscriber filtered by exactly that string.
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
        // A second live dispatcher, so the callsite's interest is not cached
        // from another test's thread, which has none: see `crates/e2e`'s
        // `capture_logs`.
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
