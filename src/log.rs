use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use std::sync::Arc;

use crate::tui::log_sink::{LogSink, MakeLogSink};
use crate::tui::session::SessionSlot;

// fuser is chatty at info!/warn! during mount lifecycle. Cap it at
// error! by default so genuine failures surface but lifecycle noise
// is silenced. object_store emits an info! ("fetching token from
// metadata server") on every cloud token fetch — cap it at warn! so the
// noise is silenced but real credential failures surface. oci_client's
// warn!s all report a registry quirk it has already worked around (no
// manifest `Location` header, chunked push falling back to monolithic),
// once per push: nothing a user can act on, so cap it at error!. Users
// raise any of them via `HEPH_LOG=fuser=debug` / `HEPH_LOG=object_store=info`
// / `HEPH_LOG=oci_client=warn`.
//
// `HEPH_LOG`, not `RUST_LOG`: heph's own variable, so a `RUST_LOG` set for
// some other Rust tool in the same shell does not reconfigure heph.
const LOG_ENV: &str = "HEPH_LOG";
const DEFAULT_FILTER: &str = "info,fuser=error,object_store=warn,oci_client=error";
const QUIET_FILTER: &str = "warn,fuser=error,oci_client=error";

/// Install the subscriber. `quiet` is `heph run --raw`, whose stderr carries only
/// failures: it lowers the default to `warn`, and `HEPH_LOG` still has the last
/// word. The filter is fixed here, so the views need no quiet form of their own:
/// `info!` is all they print on a healthy run.
///
/// The returned sink records into `session` once a run opens it.
pub fn init(quiet: bool, session: Arc<SessionSlot>) -> LogSink {
    let sink = LogSink::new_direct_with(session);

    let default_filter = if quiet { QUIET_FILTER } else { DEFAULT_FILTER };
    let (filter, directives) = match EnvFilter::try_from_env(LOG_ENV) {
        Ok(filter) => (filter, std::env::var(LOG_ENV).unwrap_or_default()),
        Err(_) => (EnvFilter::new(default_filter), default_filter.to_string()),
    };
    // Plugins get the same filter, so they drop what this subscriber would before
    // paying to forward it across the seam.
    hplugin_runtime::logs::set_plugin_log_filter(&directives, filter.max_level_hint());

    // tracing_subscriber defaults ANSI on regardless of where the writer points.
    // Our writer is stderr, so gate color on stderr's capability — otherwise a
    // redirected/piped stderr gets raw escape codes like `^[[32m INFO^[[0m`.
    let fmt_layer = fmt::layer()
        .with_target(false)
        .without_time()
        .with_ansi(sink.color_enabled())
        .with_writer(MakeLogSink::new(sink.clone()));

    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .init();

    // Bridge `log` crate records into the tracing subscriber so dependencies
    // that emit via `log` are captured. Error means it was already initialized.
    drop(tracing_log::LogTracer::init());

    sink
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_FILTER, QUIET_FILTER};
    use std::sync::{Arc, Mutex};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    /// Records the level of each event that got past the filter.
    struct Levels(Arc<Mutex<Vec<tracing::Level>>>);

    impl<S: Subscriber> Layer<S> for Levels {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            self.0.lock().expect("lock").push(*event.metadata().level());
        }
    }

    /// oci_client's warn!s (e.g. "Registry is not respecting the OCI
    /// Distribution Specification … Working around this issue...") are
    /// workarounds it already applied, once per push: the default and quiet
    /// filters drop them, and still show its errors.
    #[test]
    fn default_filters_drop_oci_client_workaround_warnings() {
        for filter in [DEFAULT_FILTER, QUIET_FILTER] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sub = tracing_subscriber::registry()
                .with(EnvFilter::new(filter))
                .with(Levels(seen.clone()));
            hcore::blocking::with_default(&tracing::Dispatch::new(sub), || {
                tracing::warn!(target: "oci_client::client", "working around");
                tracing::error!(target: "oci_client::client", "push failed");
            });
            assert_eq!(
                *seen.lock().expect("lock"),
                vec![tracing::Level::ERROR],
                "filter {filter:?}"
            );
        }
    }
}
